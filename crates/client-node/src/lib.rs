use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::collections::HashMap;

use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::future_to_promise;
use web_sys::{BinaryType, MessageEvent, WebSocket};

use firefly_client::callbacks::{CallSignal, FireflyWsClientCallback, GroupMeetingSignal, ReadUserMessagesUpto};
use firefly_client::group::FfiMlsClient;
use firefly_client::libsignal_protocol::{DeviceId, ProtocolAddress};
use firefly_client::storage::{
    FavouriteMessage, FavouriteMessageStorage, FavouriteSource, MemoryFavouriteMessageStore,
    GroupInfo, GroupInfoStorage, GroupMessage, GroupMessageStorage, KeyValueStorage,
    MemoryGroupInfoStore, MemoryGroupMessageStore, MemoryKeyStores, MemoryKeyValueStore,
    MemoryMlsGroupStateStorage, MemoryMlsKeyPackageStorage, MemoryMlsPreSharedKeyStorage,
    MemorySelfGroupKeyPackageStore, MemoryUserMessageStore, UserMessage, UserMessageStorage,
};
use firefly_core::storage_provider::{
    MlsGroupStateStorage, MlsKeyPackageStorage, MlsPreSharedKeyStorage,
};
use firefly_client::utils::{deserialize_proto, serialize_proto, HTTP_CLIENT};
use firefly_protos::firefly::{self};

/// Percent-encodes a user/server-controlled value for interpolation into a URL query.
fn encode_query_component(value: &str) -> String {
    String::from(js_sys::encode_uri_component(value))
}

#[wasm_bindgen(js_name = initLogger)]
pub fn init_logger(_file_path: String) {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Rust panic: {}", info);
        web_sys::console::error_1(&wasm_bindgen::JsValue::from_str(&msg));
    }));
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsUserMessage {
    pub id: f64,
    pub other: String,
    pub message: Vec<u8>,
    pub sent_by_other: bool,
    #[serde(default)]
    pub message_type: u32,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsGroupMessage {
    pub id: f64,
    pub group_id: f64,
    pub by: String,
    pub message: Vec<u8>,
    pub channel_id: u32,
    pub epoch: u32,
    #[serde(default)]
    pub message_type: u32,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsGroupInfo {
    pub id: f64,
    pub name: String,
    pub description: String,
    pub pending: bool,
    pub owner: String,
    pub has_local_state: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsConversation {
    pub other: String,
    pub settings: f64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsFavouriteMessage {
    pub id: f64,
    pub source: String,
    pub message_id: f64,
    pub other: Option<String>,
    pub group_id: Option<f64>,
    pub channel_id: Option<f64>,
    pub by: String,
    pub text: String,
    pub message: Vec<u8>,
    pub message_type: f64,
    pub epoch: Option<f64>,
    pub created_at: f64,
}

impl From<FavouriteMessage> for JsFavouriteMessage {
    fn from(f: FavouriteMessage) -> Self {
        Self {
            id: f.id as f64,
            source: match f.source {
                FavouriteSource::User => "user".to_string(),
                FavouriteSource::Group => "group".to_string(),
            },
            message_id: f.message_id as f64,
            other: f.other,
            group_id: f.group_id.map(|g| g as f64),
            channel_id: f.channel_id.map(|c| c as f64),
            by: f.by,
            text: f.text,
            message: f.message,
            message_type: f.message_type as f64,
            epoch: f.epoch.map(|e| e as f64),
            created_at: f.created_at as f64,
        }
    }
}

impl From<JsFavouriteMessage> for FavouriteMessage {
    fn from(j: JsFavouriteMessage) -> Self {
        Self {
            id: j.id as u64,
            source: if j.source == "user" {
                FavouriteSource::User
            } else {
                FavouriteSource::Group
            },
            message_id: j.message_id as u64,
            other: j.other,
            group_id: j.group_id.map(|g| g as u64),
            channel_id: j.channel_id.map(|c| c as u32),
            by: j.by,
            text: j.text,
            message: j.message,
            message_type: j.message_type as u32,
            epoch: j.epoch.map(|e| e as u32),
            created_at: j.created_at as u64,
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JsSearchResultItem {
    pub source: String,
    pub message_id: f64,
    pub group_id: Option<f64>,
    pub channel_id: Option<f64>,
    pub other: Option<String>,
    pub by: String,
    pub text: String,
    pub snippet: String,
    pub message_type: f64,
    pub epoch: Option<f64>,
    pub score: f64,
}

fn extract_user_text(message: &[u8]) -> String {
    if let Ok(inner) = deserialize_proto::<firefly::UserMessageInner>(message) {
        match inner.message {
            firefly::mod_UserMessageInner::OneOfmessage::messagePayload(p) => return p.text.to_string(),
            firefly::mod_UserMessageInner::OneOfmessage::plainText(b) => return String::from_utf8_lossy(&b).to_string(),
            _ => {}
        }
    }
    String::from_utf8_lossy(message).to_string()
}

fn extract_group_text(message: &[u8]) -> String {
    if let Ok(inner) = deserialize_proto::<firefly::GroupMessageInner>(message) {
        if let firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) = inner.message {
            return p.text.to_string();
        }
    }
    String::from_utf8_lossy(message).to_string()
}

struct WasmClientCallbacks {
    name: String,
    token: Arc<Mutex<Option<String>>>,
    on_message_fn: Option<js_sys::Function>,
    on_group_message_fn: Option<js_sys::Function>,
    on_group_joined_fn: Option<js_sys::Function>,
    on_group_members_changed_fn: Option<js_sys::Function>,
    on_call_signal_fn: Option<js_sys::Function>,
    on_group_meeting_signal_fn: Option<js_sys::Function>,
    on_read_user_messages_upto_fn: Option<js_sys::Function>,
    get_access_token_fn: Option<js_sys::Function>,
}

#[async_trait::async_trait]
impl FireflyWsClientCallback for WasmClientCallbacks {
    fn name(&self) -> &str {
        &self.name
    }

    async fn get_access_token(&self) -> Option<String> {
        if let Some(ref f) = self.get_access_token_fn {
            if let Ok(res) = f.call0(&JsValue::NULL) {
                if let Some(s) = res.as_string() {
                    *self.token.lock().unwrap() = Some(s.clone());
                    return Some(s);
                }
            }
        }
        self.token.lock().unwrap().clone()
    }

    async fn on_message(&self, message: UserMessage) {
        if let Some(ref f) = self.on_message_fn {
            let msg = JsUserMessage {
                id: message.id as f64,
                other: message.other,
                message: message.message,
                sent_by_other: message.sent_by_other,
                message_type: message.message_type,
            };
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = f.call2(&JsValue::NULL, &JsValue::NULL, &JsValue::from_str(&json));
            }
        }
    }

    async fn on_group_message(&self, group_message: GroupMessage) {
        if let Some(ref f) = self.on_group_message_fn {
            let msg = JsGroupMessage {
                id: group_message.id as f64,
                group_id: group_message.group_id as f64,
                by: group_message.by,
                message: group_message.message,
                channel_id: group_message.channel_id,
                epoch: group_message.epoch,
                message_type: group_message.message_type,
            };
            if let Ok(json) = serde_json::to_string(&msg) {
                let _ = f.call2(&JsValue::NULL, &JsValue::NULL, &JsValue::from_str(&json));
            }
        }
    }

    async fn on_group_joined(&self, group_id: u64) {
        if let Some(ref f) = self.on_group_joined_fn {
            let _ = f.call1(&JsValue::NULL, &JsValue::from_f64(group_id as f64));
        }
    }

    async fn on_group_members_changed(&self, group_id: u64, added: Vec<String>, removed: Vec<String>) {
        if let Some(ref f) = self.on_group_members_changed_fn {
            let to_array = |names: Vec<String>| names.into_iter().map(JsValue::from).collect::<js_sys::Array>();
            let _ = f.call3(&JsValue::NULL, &JsValue::from_f64(group_id as f64), &to_array(added), &to_array(removed));
        }
    }

    async fn on_call_signal(&self, signal: CallSignal) {
        if let Some(ref f) = self.on_call_signal_fn {
            let obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&obj, &"callId".into(), &(signal.call_id as f64).into());
            let _ = js_sys::Reflect::set(&obj, &"senderUsername".into(), &signal.sender_username.into());
            let _ = js_sys::Reflect::set(&obj, &"receiverUsername".into(), &signal.receiver_username.into());
            let _ = js_sys::Reflect::set(&obj, &"signalType".into(), &signal.signal_type.into());
            let _ = js_sys::Reflect::set(&obj, &"sdp".into(), &signal.sdp.into());
            let _ = js_sys::Reflect::set(&obj, &"candidate".into(), &signal.candidate.into());
            let _ = js_sys::Reflect::set(&obj, &"sdpMLineIndex".into(), &signal.sdp_m_line_index.into());
            let _ = js_sys::Reflect::set(&obj, &"sdpMid".into(), &signal.sdp_mid.into());
            let _ = js_sys::Reflect::set(&obj, &"senderDeviceId".into(), &signal.sender_device_id.into());
            let _ = f.call1(&JsValue::NULL, &obj);
        }
    }

    async fn on_group_meeting_signal(&self, signal: GroupMeetingSignal) {
        if let Some(ref f) = self.on_group_meeting_signal_fn {
            let obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&obj, &"groupId".into(), &(signal.group_id as f64).into());
            let _ = js_sys::Reflect::set(&obj, &"channelId".into(), &signal.channel_id.into());
            let _ = js_sys::Reflect::set(&obj, &"sessionId".into(), &(signal.session_id as f64).into());
            let _ = js_sys::Reflect::set(&obj, &"signalType".into(), &signal.signal_type.into());
            let _ = js_sys::Reflect::set(&obj, &"username".into(), &signal.username.into());
            let _ = js_sys::Reflect::set(&obj, &"cfMeetingId".into(), &signal.cf_meeting_id.into());
            let _ = f.call1(&JsValue::NULL, &obj);
        }
    }

    async fn on_read_user_messages_upto(&self, read: ReadUserMessagesUpto) {
        if let Some(ref f) = self.on_read_user_messages_upto_fn {
            let obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&obj, &"other".into(), &read.other.into());
            let _ = js_sys::Reflect::set(&obj, &"uptoMessageId".into(), &(read.upto_message_id as f64).into());
            let _ = f.call1(&JsValue::NULL, &obj);
        }
    }
}


async fn call_js_async(fn_val: &js_sys::Function, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let this = JsValue::NULL;
    let res = match args.len() {
        0 => fn_val.call0(&this)?,
        1 => fn_val.call1(&this, &args[0])?,
        2 => fn_val.call2(&this, &args[0], &args[1])?,
        3 => fn_val.call3(&this, &args[0], &args[1], &args[2])?,
        _ => {
            let arr = js_sys::Array::new();
            for a in args {
                arr.push(a);
            }
            fn_val.apply(&this, &arr)?
        }
    };
    if res.is_instance_of::<js_sys::Promise>() {
        let promise = js_sys::Promise::from(res);
        send_wrapper::SendWrapper::new(wasm_bindgen_futures::JsFuture::from(promise)).await
    } else {
        Ok(res)
    }
}

fn get_js_fn(obj: &JsValue, names: &[&str]) -> Option<js_sys::Function> {
    for name in names {
        if let Ok(val) = js_sys::Reflect::get(obj, &JsValue::from_str(name)) {
            if let Ok(func) = val.dyn_into::<js_sys::Function>() {
                return Some(func);
            }
        }
    }
    None
}

fn get_sub_obj(obj: &JsValue, names: &[&str]) -> Option<JsValue> {
    for name in names {
        if let Ok(val) = js_sys::Reflect::get(obj, &JsValue::from_str(name)) {
            if !val.is_null() && !val.is_undefined() {
                return Some(val);
            }
        }
    }
    None
}

unsafe impl Send for JsUserMessageStorage {}
unsafe impl Sync for JsUserMessageStorage {}
unsafe impl Send for JsGroupMessageStorage {}
unsafe impl Sync for JsGroupMessageStorage {}
unsafe impl Send for JsGroupInfoStorage {}
unsafe impl Sync for JsGroupInfoStorage {}
unsafe impl Send for JsKeyValueStorage {}
unsafe impl Sync for JsKeyValueStorage {}
unsafe impl Send for JsMlsKeyPackageStorage {}
unsafe impl Sync for JsMlsKeyPackageStorage {}
unsafe impl Send for JsMlsGroupStateStorage {}
unsafe impl Sync for JsMlsGroupStateStorage {}
unsafe impl Send for JsMlsPreSharedKeyStorage {}
unsafe impl Sync for JsMlsPreSharedKeyStorage {}

pub struct JsUserMessageStorage {
    js_add: Option<js_sys::Function>,
    js_get: Option<js_sys::Function>,
    fallback: Arc<dyn UserMessageStorage>,
}

#[async_trait::async_trait]
impl UserMessageStorage for JsUserMessageStorage {
    async fn add(
        &self,
        id: u64,
        other: &str,
        message: &[u8],
        sent_by_other: bool,
        message_type: u32,
    ) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_add {
            let msg_arr = js_sys::Uint8Array::from(message);
            let msg_obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&msg_obj, &"id".into(), &JsValue::from_f64(id as f64));
            let _ = js_sys::Reflect::set(&msg_obj, &"other".into(), &JsValue::from_str(other));
            let _ = js_sys::Reflect::set(&msg_obj, &"from".into(), &JsValue::from_str(if sent_by_other { other } else { "" }));
            let _ = js_sys::Reflect::set(&msg_obj, &"to".into(), &JsValue::from_str(if !sent_by_other { other } else { "" }));
            let _ = js_sys::Reflect::set(&msg_obj, &"message".into(), &msg_arr);
            let _ = js_sys::Reflect::set(&msg_obj, &"sentByOther".into(), &JsValue::from_bool(sent_by_other));
            let _ = js_sys::Reflect::set(&msg_obj, &"messageType".into(), &JsValue::from_f64(message_type as f64));

            let args = if f.length() <= 1 {
                vec![msg_obj.into()]
            } else {
                vec![
                    JsValue::from_f64(id as f64),
                    JsValue::from_str(other),
                    msg_arr.into(),
                    JsValue::from_bool(sent_by_other),
                    JsValue::from_f64(message_type as f64),
                ]
            };
            let _ = call_js_async(f, &args).await;
        }
        self.fallback.add(id, other, message, sent_by_other, message_type).await
    }

    async fn get_last_messages_of(
        &self,
        other: &str,
        before: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<UserMessage>> {
        if let Some(ref f) = self.js_get {
            if let Ok(res) = call_js_async(
                f,
                &[
                    JsValue::from_str(other),
                    JsValue::from_f64(before as f64),
                    JsValue::from_f64(limit as f64),
                ],
            )
            .await
            {
                if js_sys::Array::is_array(&res) {
                    let arr = js_sys::Array::from(&res);
                    let mut list = Vec::new();
                    for i in 0..arr.length() {
                        let obj = arr.get(i);
                        let id = js_sys::Reflect::get(&obj, &"id".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u64;
                        let other_str = js_sys::Reflect::get(&obj, &"other".into())
                            .ok()
                            .and_then(|v| v.as_string())
                            .unwrap_or_else(|| other.to_string());
                        let sent_by_other = js_sys::Reflect::get(&obj, &"sentByOther".into())
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let msg_bytes = js_sys::Reflect::get(&obj, &"message".into())
                            .ok()
                            .map(|v| js_sys::Uint8Array::from(v).to_vec())
                            .unwrap_or_default();
                        let message_type = js_sys::Reflect::get(&obj, &"messageType".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u32;
                        list.push(UserMessage {
                            id,
                            other: other_str,
                            message: msg_bytes,
                            sent_by_other,
                            message_type,
                        });
                    }
                    return Ok(list);
                }
            }
        }
        self.fallback.get_last_messages_of(other, before, limit).await
    }

    async fn get_pinned_messages_of(&self, other: &str) -> anyhow::Result<Vec<UserMessage>> {
        self.fallback.get_pinned_messages_of(other).await
    }

    async fn update_message_type(
        &self,
        other: &str,
        id: u64,
        message_type: u32,
    ) -> anyhow::Result<()> {
        self.fallback.update_message_type(other, id, message_type).await
    }
}

pub struct JsGroupMessageStorage {
    js_add: Option<js_sys::Function>,
    js_get: Option<js_sys::Function>,
    js_get_last: Option<js_sys::Function>,
    js_delete_by_group: Option<js_sys::Function>,
    js_update_cursor: Option<js_sys::Function>,
    fallback: Arc<dyn GroupMessageStorage>,
}

#[async_trait::async_trait]
impl GroupMessageStorage for JsGroupMessageStorage {
    async fn add(
        &self,
        id: u64,
        group_id: u64,
        channel_id: u32,
        epoch: u32,
        by: &str,
        message: &[u8],
        message_type: u32,
    ) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_add {
            let msg_arr = js_sys::Uint8Array::from(message);
            let msg_obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&msg_obj, &"id".into(), &JsValue::from_f64(id as f64));
            let _ = js_sys::Reflect::set(&msg_obj, &"groupId".into(), &JsValue::from_f64(group_id as f64));
            let _ = js_sys::Reflect::set(&msg_obj, &"channelId".into(), &JsValue::from_f64(channel_id as f64));
            let _ = js_sys::Reflect::set(&msg_obj, &"epoch".into(), &JsValue::from_f64(epoch as f64));
            let _ = js_sys::Reflect::set(&msg_obj, &"by".into(), &JsValue::from_str(by));
            let _ = js_sys::Reflect::set(&msg_obj, &"from".into(), &JsValue::from_str(by));
            let _ = js_sys::Reflect::set(&msg_obj, &"message".into(), &msg_arr);
            let _ = js_sys::Reflect::set(&msg_obj, &"messageType".into(), &JsValue::from_f64(message_type as f64));

            let args = if f.length() <= 1 {
                vec![msg_obj.into()]
            } else {
                vec![
                    JsValue::from_f64(id as f64),
                    JsValue::from_f64(group_id as f64),
                    JsValue::from_f64(channel_id as f64),
                    JsValue::from_f64(epoch as f64),
                    JsValue::from_str(by),
                    msg_arr.into(),
                    JsValue::from_f64(message_type as f64),
                ]
            };
            let _ = call_js_async(f, &args).await;
        }
        self.fallback
            .add(id, group_id, channel_id, epoch, by, message, message_type)
            .await
    }

    async fn get(
        &self,
        group_id: u64,
        start_before: u64,
        limit: u32,
    ) -> anyhow::Result<Vec<GroupMessage>> {
        if let Some(ref f) = self.js_get {
            if let Ok(res) = call_js_async(
                f,
                &[
                    JsValue::from_f64(group_id as f64),
                    JsValue::from_f64(start_before as f64),
                    JsValue::from_f64(limit as f64),
                ],
            )
            .await
            {
                if js_sys::Array::is_array(&res) {
                    let arr = js_sys::Array::from(&res);
                    let mut list = Vec::new();
                    for i in 0..arr.length() {
                        let obj = arr.get(i);
                        let id = js_sys::Reflect::get(&obj, &"id".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u64;
                        let gid = js_sys::Reflect::get(&obj, &"groupId".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(group_id as f64) as u64;
                        let by_str = js_sys::Reflect::get(&obj, &"by".into())
                            .ok()
                            .and_then(|v| v.as_string())
                            .or_else(|| {
                                js_sys::Reflect::get(&obj, &"from".into())
                                    .ok()
                                    .and_then(|v| v.as_string())
                            })
                            .unwrap_or_default();
                        let channel_id = js_sys::Reflect::get(&obj, &"channelId".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u32;
                        let epoch = js_sys::Reflect::get(&obj, &"epoch".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u32;
                        let msg_bytes = js_sys::Reflect::get(&obj, &"message".into())
                            .ok()
                            .map(|v| js_sys::Uint8Array::from(v).to_vec())
                            .unwrap_or_default();
                        let message_type = js_sys::Reflect::get(&obj, &"messageType".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .unwrap_or(0.0) as u32;
                        list.push(GroupMessage {
                            id,
                            group_id: gid,
                            by: by_str,
                            message: msg_bytes,
                            channel_id,
                            epoch,
                            message_type,
                        });
                    }
                    return Ok(list);
                }
            }
        }
        self.fallback.get(group_id, start_before, limit).await
    }

    async fn get_pinned_messages(&self, group_id: u64) -> anyhow::Result<Vec<GroupMessage>> {
        self.fallback.get_pinned_messages(group_id).await
    }

    async fn update_message_type(
        &self,
        group_id: u64,
        id: u64,
        message_type: u32,
    ) -> anyhow::Result<()> {
        self.fallback.update_message_type(group_id, id, message_type).await
    }

    async fn get_last_message_of_group(&self, group_id: u64) -> anyhow::Result<GroupMessage> {
        if let Some(ref f) = self.js_get_last {
            if let Ok(res) = call_js_async(f, &[JsValue::from_f64(group_id as f64)]).await {
                if !res.is_null() && !res.is_undefined() {
                    let id = js_sys::Reflect::get(&res, &"id".into())
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as u64;
                    let gid = js_sys::Reflect::get(&res, &"groupId".into())
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(group_id as f64) as u64;
                    let by_str = js_sys::Reflect::get(&res, &"by".into())
                        .ok()
                        .and_then(|v| v.as_string())
                        .or_else(|| {
                            js_sys::Reflect::get(&res, &"from".into())
                                .ok()
                                .and_then(|v| v.as_string())
                        })
                        .unwrap_or_default();
                    let channel_id = js_sys::Reflect::get(&res, &"channelId".into())
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as u32;
                    let epoch = js_sys::Reflect::get(&res, &"epoch".into())
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as u32;
                    let msg_bytes = js_sys::Reflect::get(&res, &"message".into())
                        .ok()
                        .map(|v| js_sys::Uint8Array::from(v).to_vec())
                        .unwrap_or_default();
                    let message_type = js_sys::Reflect::get(&res, &"messageType".into())
                        .ok()
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0) as u32;
                    return Ok(GroupMessage {
                        id,
                        group_id: gid,
                        by: by_str,
                        message: msg_bytes,
                        channel_id,
                        epoch,
                        message_type,
                    });
                }
            }
        }
        self.fallback.get_last_message_of_group(group_id).await
    }

    async fn delete_by_group_id(&self, group_id: u64) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_delete_by_group {
            let _ = call_js_async(f, &[JsValue::from_f64(group_id as f64)]).await;
        }
        self.fallback.delete_by_group_id(group_id).await
    }

    async fn update_cursor(&self, id: u64, group_id: u64, epoch: u32) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_update_cursor {
            let _ = call_js_async(
                f,
                &[
                    JsValue::from_f64(id as f64),
                    JsValue::from_f64(group_id as f64),
                    JsValue::from_f64(epoch as f64),
                ],
            )
            .await;
        }
        self.fallback.update_cursor(id, group_id, epoch).await
    }
}

pub struct JsGroupInfoStorage {
    js_get_all: Option<js_sys::Function>,
    js_get: Option<js_sys::Function>,
    js_set: Option<js_sys::Function>,
    js_delete: Option<js_sys::Function>,
    fallback: Arc<dyn GroupInfoStorage>,
}

#[async_trait::async_trait]
impl GroupInfoStorage for JsGroupInfoStorage {
    async fn get_all(&self) -> anyhow::Result<Vec<GroupInfo>> {
        if let Some(ref f) = self.js_get_all {
            if let Ok(res) = call_js_async(f, &[]).await {
                if js_sys::Array::is_array(&res) {
                    let arr = js_sys::Array::from(&res);
                    let mut list = Vec::new();
                    for i in 0..arr.length() {
                        let obj = arr.get(i);
                        let id = js_sys::Reflect::get(&obj, &"id".into())
                            .ok()
                            .and_then(|v| v.as_f64())
                            .or_else(|| {
                                js_sys::Reflect::get(&obj, &"groupId".into())
                                    .ok()
                                    .and_then(|v| v.as_f64())
                            })
                            .unwrap_or(0.0) as u64;
                        let name = js_sys::Reflect::get(&obj, &"name".into())
                            .ok()
                            .and_then(|v| v.as_string())
                            .unwrap_or_default();
                        let description = js_sys::Reflect::get(&obj, &"description".into())
                            .ok()
                            .and_then(|v| v.as_string())
                            .unwrap_or_default();
                        let identifier = js_sys::Reflect::get(&obj, &"identifier".into())
                            .ok()
                            .map(|v| js_sys::Uint8Array::from(v).to_vec())
                            .unwrap_or_default();
                        list.push(GroupInfo {
                            id,
                            name,
                            description,
                            identifier,
                        });
                    }
                    return Ok(list);
                }
            }
        }
        self.fallback.get_all().await
    }

    async fn get(&self, id: u64) -> anyhow::Result<GroupInfo> {
        if let Some(ref f) = self.js_get {
            if let Ok(res) = call_js_async(f, &[JsValue::from_f64(id as f64)]).await {
                if !res.is_null() && !res.is_undefined() {
                    let name = js_sys::Reflect::get(&res, &"name".into())
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    let description = js_sys::Reflect::get(&res, &"description".into())
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    let identifier = js_sys::Reflect::get(&res, &"identifier".into())
                        .ok()
                        .map(|v| js_sys::Uint8Array::from(v).to_vec())
                        .unwrap_or_default();
                    return Ok(GroupInfo {
                        id,
                        name,
                        description,
                        identifier,
                    });
                }
            }
        }
        self.fallback.get(id).await
    }

    async fn set(
        &self,
        id: u64,
        name: String,
        description: String,
        group_state_id: Vec<u8>,
    ) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_set {
            let ident_arr = js_sys::Uint8Array::from(group_state_id.as_slice());
            let info_obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&info_obj, &"id".into(), &JsValue::from_f64(id as f64));
            let _ = js_sys::Reflect::set(&info_obj, &"groupId".into(), &JsValue::from_f64(id as f64));
            let _ = js_sys::Reflect::set(&info_obj, &"name".into(), &JsValue::from_str(&name));
            let _ = js_sys::Reflect::set(&info_obj, &"description".into(), &JsValue::from_str(&description));
            let _ = js_sys::Reflect::set(&info_obj, &"identifier".into(), &ident_arr);

            let args = if f.length() <= 1 {
                vec![info_obj.into()]
            } else {
                vec![
                    JsValue::from_f64(id as f64),
                    JsValue::from_str(&name),
                    JsValue::from_str(&description),
                    ident_arr.into(),
                ]
            };
            let _ = call_js_async(f, &args).await;
        }
        self.fallback
            .set(id, name, description, group_state_id)
            .await
    }

    async fn delete(&self, id: u64) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_delete {
            let _ = call_js_async(f, &[JsValue::from_f64(id as f64)]).await;
        }
        self.fallback.delete(id).await
    }
}

/// Optional `signalStateStorage { load(), save(bytes) }` provider. The Signal stores live in
/// memory; this keeps a snapshot of them so identity and sessions survive restarts.
pub struct SignalStateStorage {
    js_load: Option<js_sys::Function>,
    js_save: Option<js_sys::Function>,
}

unsafe impl Send for SignalStateStorage {}
unsafe impl Sync for SignalStateStorage {}

impl SignalStateStorage {
    async fn load(&self) -> Result<Option<Vec<u8>>, JsValue> {
        let Some(ref f) = self.js_load else {
            return Ok(None);
        };
        let res = call_js_async(f, &[]).await?;
        if res.is_null() || res.is_undefined() {
            return Ok(None);
        }
        let bytes = js_sys::Uint8Array::from(res).to_vec();
        Ok(if bytes.is_empty() { None } else { Some(bytes) })
    }

    async fn save(&self, stores: &MemoryKeyStores) {
        let Some(ref f) = self.js_save else {
            return;
        };
        let result = match stores.export_snapshot().await {
            Ok(bytes) => call_js_async(f, &[js_sys::Uint8Array::from(bytes.as_slice()).into()])
                .await
                .map(|_| ())
                .map_err(|e| format!("{:?}", e)),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = result {
            web_sys::console::error_1(&JsValue::from_str(&format!("failed to save signal state: {}", e)));
        }
    }
}

pub struct JsKeyValueStorage {
    js_get: Option<js_sys::Function>,
    js_set: Option<js_sys::Function>,
    js_update_last_received_message_id: Option<js_sys::Function>,
    fallback: Arc<dyn KeyValueStorage>,
}

#[async_trait::async_trait]
impl KeyValueStorage for JsKeyValueStorage {
    async fn get(&self, key: &str) -> anyhow::Result<String> {
        if let Some(ref f) = self.js_get {
            if let Ok(res) = call_js_async(f, &[JsValue::from_str(key)]).await {
                if let Some(s) = res.as_string() {
                    return Ok(s);
                }
            }
        }
        self.fallback.get(key).await
    }

    async fn set(&self, key: &str, value: &str) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_set {
            let _ = call_js_async(f, &[JsValue::from_str(key), JsValue::from_str(value)]).await;
        }
        self.fallback.set(key, value).await
    }

    async fn update_last_received_message_id(
        &self,
        last_received_message_id: u64,
    ) -> anyhow::Result<()> {
        if let Some(ref f) = self.js_update_last_received_message_id {
            let _ = call_js_async(f, &[JsValue::from_f64(last_received_message_id as f64)]).await;
        }
        self.fallback.update_last_received_message_id(last_received_message_id).await
    }
}

pub struct JsMlsKeyPackageStorage {
    js_insert: Option<js_sys::Function>,
    js_delete: Option<js_sys::Function>,
    js_get: Option<js_sys::Function>,
    fallback: Arc<dyn MlsKeyPackageStorage>,
}

#[async_trait::async_trait]
impl MlsKeyPackageStorage for JsMlsKeyPackageStorage {
    async fn insert(&self, id: Vec<u8>, key_package_data: Vec<u8>) -> bool {
        if let Some(ref f) = self.js_insert {
            let id_arr = js_sys::Uint8Array::from(id.as_slice());
            let data_arr = js_sys::Uint8Array::from(key_package_data.as_slice());
            let _ = call_js_async(f, &[id_arr.into(), data_arr.into()]).await;
        }
        self.fallback.insert(id, key_package_data).await
    }

    async fn delete(&self, id: Vec<u8>) -> bool {
        if let Some(ref f) = self.js_delete {
            let id_arr = js_sys::Uint8Array::from(id.as_slice());
            let _ = call_js_async(f, &[id_arr.into()]).await;
        }
        self.fallback.delete(id).await
    }

    async fn get(&self, id: Vec<u8>) -> Option<Vec<u8>> {
        if let Some(ref f) = self.js_get {
            let id_arr = js_sys::Uint8Array::from(id.as_slice());
            if let Ok(res) = call_js_async(f, &[id_arr.into()]).await {
                if !res.is_null() && !res.is_undefined() {
                    return Some(js_sys::Uint8Array::from(res).to_vec());
                }
            }
        }
        self.fallback.get(id).await
    }
}

pub struct JsMlsPreSharedKeyStorage {
    js_get: Option<js_sys::Function>,
    fallback: Arc<dyn MlsPreSharedKeyStorage>,
}

#[async_trait::async_trait]
impl MlsPreSharedKeyStorage for JsMlsPreSharedKeyStorage {
    async fn get(&self, id: Vec<u8>) -> Option<Vec<u8>> {
        if let Some(ref f) = self.js_get {
            let id_arr = js_sys::Uint8Array::from(id.as_slice());
            if let Ok(res) = call_js_async(f, &[id_arr.into()]).await {
                if !res.is_null() && !res.is_undefined() {
                    return Some(js_sys::Uint8Array::from(res).to_vec());
                }
            }
        }
        self.fallback.get(id).await
    }
}

pub struct JsMlsGroupStateStorage {
    js_state: Option<js_sys::Function>,
    js_epoch: Option<js_sys::Function>,
    js_write: Option<js_sys::Function>,
    js_max_epoch_id: Option<js_sys::Function>,
    fallback: Arc<dyn MlsGroupStateStorage>,
}

#[async_trait::async_trait]
impl MlsGroupStateStorage for JsMlsGroupStateStorage {
    async fn state(&self, group_id: Vec<u8>) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        if let Some(ref f) = self.js_state {
            let gid_arr = js_sys::Uint8Array::from(group_id.as_slice());
            if let Ok(res) = call_js_async(f, &[gid_arr.into()]).await {
                if !res.is_null() && !res.is_undefined() {
                    return Some(zeroize::Zeroizing::new(js_sys::Uint8Array::from(res).to_vec()));
                }
            }
        }
        self.fallback.state(group_id).await
    }

    async fn epoch(&self, group_id: Vec<u8>, epoch_id: u64) -> Option<zeroize::Zeroizing<Vec<u8>>> {
        if let Some(ref f) = self.js_epoch {
            let gid_arr = js_sys::Uint8Array::from(group_id.as_slice());
            if let Ok(res) = call_js_async(f, &[gid_arr.into(), JsValue::from_f64(epoch_id as f64)]).await {
                if !res.is_null() && !res.is_undefined() {
                    return Some(zeroize::Zeroizing::new(js_sys::Uint8Array::from(res).to_vec()));
                }
            }
        }
        self.fallback.epoch(group_id, epoch_id).await
    }

    async fn write(
        &self,
        group_id: Vec<u8>,
        state_data: zeroize::Zeroizing<Vec<u8>>,
        epoch_inserts: std::collections::HashMap<u64, zeroize::Zeroizing<Vec<u8>>>,
        epoch_updates: std::collections::HashMap<u64, zeroize::Zeroizing<Vec<u8>>>,
    ) -> bool {
        if let Some(ref f) = self.js_write {
            let gid_arr = js_sys::Uint8Array::from(group_id.as_slice());
            let state_arr = js_sys::Uint8Array::from(state_data.as_slice());
            let ins_obj = js_sys::Object::new();
            for (k, v) in &epoch_inserts {
                let _ = js_sys::Reflect::set(&ins_obj, &k.to_string().into(), &js_sys::Uint8Array::from(v.as_slice()).into());
            }
            let upd_obj = js_sys::Object::new();
            for (k, v) in &epoch_updates {
                let _ = js_sys::Reflect::set(&upd_obj, &k.to_string().into(), &js_sys::Uint8Array::from(v.as_slice()).into());
            }
            let _ = call_js_async(f, &[gid_arr.into(), state_arr.into(), ins_obj.into(), upd_obj.into()]).await;
        }
        self.fallback.write(group_id, state_data, epoch_inserts, epoch_updates).await
    }

    async fn max_epoch_id(&self, group_id: Vec<u8>) -> Option<u64> {
        if let Some(ref f) = self.js_max_epoch_id {
            let gid_arr = js_sys::Uint8Array::from(group_id.as_slice());
            if let Ok(res) = call_js_async(f, &[gid_arr.into()]).await {
                if let Some(n) = res.as_f64() {
                    return Some(n as u64);
                }
            }
        }
        self.fallback.max_epoch_id(group_id).await
    }
}

pub struct JsFavouriteMessageStorage {
    fallback: Arc<dyn FavouriteMessageStorage>,
}

unsafe impl Send for JsFavouriteMessageStorage {}
unsafe impl Sync for JsFavouriteMessageStorage {}

#[async_trait::async_trait]
impl FavouriteMessageStorage for JsFavouriteMessageStorage {
    async fn add(&self, favourite: FavouriteMessage) -> anyhow::Result<u64> {
        self.fallback.add(favourite).await
    }
    async fn remove_user_favourite(&self, other: &str, message_id: u64) -> anyhow::Result<bool> {
        self.fallback.remove_user_favourite(other, message_id).await
    }
    async fn remove_group_favourite(&self, group_id: u64, message_id: u64) -> anyhow::Result<bool> {
        self.fallback.remove_group_favourite(group_id, message_id).await
    }
    async fn remove_by_id(&self, favourite_id: u64) -> anyhow::Result<bool> {
        self.fallback.remove_by_id(favourite_id).await
    }
    async fn is_user_favourite(&self, other: &str, message_id: u64) -> anyhow::Result<bool> {
        self.fallback.is_user_favourite(other, message_id).await
    }
    async fn is_group_favourite(&self, group_id: u64, message_id: u64) -> anyhow::Result<bool> {
        self.fallback.is_group_favourite(group_id, message_id).await
    }
    async fn get_by_id(&self, favourite_id: u64) -> anyhow::Result<Option<FavouriteMessage>> {
        self.fallback.get_by_id(favourite_id).await
    }
    async fn get_all(&self, limit: u32, offset: u32) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.fallback.get_all(limit, offset).await
    }
    async fn get_user_favourites(&self, other: Option<&str>, limit: u32, offset: u32) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.fallback.get_user_favourites(other, limit, offset).await
    }
    async fn get_group_favourites(&self, group_id: Option<u64>, channel_id: Option<u32>, limit: u32, offset: u32) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.fallback.get_group_favourites(group_id, channel_id, limit, offset).await
    }
    async fn clear_all(&self) -> anyhow::Result<()> {
        self.fallback.clear_all().await
    }
}

#[wasm_bindgen]
pub struct FireflyClientNode {
    key_stores: Arc<tokio::sync::RwLock<MemoryKeyStores>>,
    signal_state: Arc<SignalStateStorage>,
    key_value_store: Arc<dyn KeyValueStorage>,
    group_messages_store: Arc<dyn GroupMessageStorage>,
    user_messages_store: Arc<dyn UserMessageStorage>,
    favourite_messages_store: Arc<dyn FavouriteMessageStorage>,
    group_info_store: Arc<dyn GroupInfoStorage>,
    key_package_storage: Arc<dyn MlsKeyPackageStorage>,
    group_state_storage: Arc<dyn MlsGroupStateStorage>,
    psk_storage: Arc<dyn MlsPreSharedKeyStorage>,
    mls_client: Arc<tokio::sync::RwLock<Option<Arc<FfiMlsClient>>>>,
    callbacks: Arc<WasmClientCallbacks>,
    token: Arc<Mutex<Option<String>>>,
    firefly_base_url: String,
    firefly_base_ws_url: String,
    ws: Arc<tokio::sync::RwLock<Option<WebSocket>>>,
    connection_state: Arc<tokio::sync::RwLock<String>>,
    is_initialized: Arc<AtomicBool>,
    disposed: Arc<AtomicBool>,
    address_id: Arc<AtomicU64>,
    device_id: Arc<AtomicU32>,
    pending_requests: Arc<tokio::sync::RwLock<HashMap<u32, tokio::sync::oneshot::Sender<Vec<u8>>>>>,
    next_request_id: Arc<AtomicU32>,
}

async fn sync_group_members(
    group: &firefly_client::group::FfiMlsGroup,
    key_value_store: &Arc<dyn KeyValueStorage>,
    callbacks: &Arc<WasmClientCallbacks>,
) {
    firefly_client::members::sync_group_members(group, key_value_store.as_ref(), callbacks.as_ref()).await;
}

async fn join_groups_helper(
    base_url: &str,
    token: &str,
    address_id: u64,
    device_id: u8,
    mls: &Arc<FfiMlsClient>,
    group_info_store: &Arc<dyn GroupInfoStorage>,
    group_messages_store: &Arc<dyn GroupMessageStorage>,
    key_value_store: &Arc<dyn KeyValueStorage>,
    callbacks: &Arc<WasmClientCallbacks>,
) -> anyhow::Result<()> {
    let url = format!(
        "{}/group/invites?address={}&device_id={}",
        base_url, address_id, device_id
    );
    let response = HTTP_CLIENT.get(&url).bearer_auth(token).send().await?;
    if !response.status().is_success() {
        return Ok(());
    }
    let bytes = response.bytes().await?;
    let invites = deserialize_proto::<firefly::GroupInvites<'_>>(&bytes)?;

    for invite in invites.invites.iter() {
        let group_id = invite.groupId;
        match mls.join_group(group_id, invite.welcomeMessage.to_vec()).await {
            Ok(group) => {
                let _ = group.save().await;
                let grp_url = format!("{}/group?id={}", base_url, group_id);
                if let Ok(resp) = HTTP_CLIENT.get(&grp_url).bearer_auth(token).send().await {
                    if resp.status().is_success() {
                        if let Ok(b) = resp.bytes().await {
                            if let Ok(info) = deserialize_proto::<firefly::Group>(&b) {
                                let ident = group.group_identifier().await.unwrap_or_default();
                                let _ = group_info_store.set(group_id, info.name.to_string(), info.description.to_string(), ident).await;
                                let _ = group_messages_store.update_cursor(invite.commitId, group_id, group.epoch().await as u32).await;
                            }
                        }
                    }
                }
                let member_url = format!("{}/group/member?groupId={}&address={}", base_url, group_id, address_id);
                let update = firefly::GroupMemberUpdate {
                    group_id,
                    last_epoch: group.epoch().await as u32,
                    last_message_seen: invite.commitId,
                };
                if let Ok(body) = serialize_proto(&update) {
                    let _ = HTTP_CLIENT.post(member_url).bearer_auth(token).body(body.to_vec()).send().await;
                }
                sync_group_members(&group, key_value_store, callbacks).await;
                callbacks.on_group_joined(group_id).await;
            }
            Err(e) => {
                web_sys::console::error_1(&JsValue::from_str(&format!("join_group error: {:?}", e)));
            }
        }
    }

    if !invites.invites.is_empty() {
        let mut del_url = format!("{}/group/invites?address={}&groupIds=", base_url, address_id);
        firefly_client::utils::write_url_comma_seperated(&mut del_url, invites.invites.iter().map(|x| x.groupId))?;
        let _ = HTTP_CLIENT.delete(&del_url).bearer_auth(token).send().await;
    }
    Ok(())
}

#[wasm_bindgen]
impl FireflyClientNode {
    #[wasm_bindgen]
    pub fn create(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        _retry_interval_in_ms: f64,
        callbacks_obj: JsValue,
        _key_stores_pathname: String,
        _request_timeout_in_ms: f64,
    ) -> js_sys::Promise {
        future_to_promise(async move {
            let initial_token = js_sys::Reflect::get(&callbacks_obj, &"initialToken".into())
                .ok()
                .and_then(|v| v.as_string());
            let name = js_sys::Reflect::get(&callbacks_obj, &"name".into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();

            let get_access_token_fn = js_sys::Reflect::get(&callbacks_obj, &"getAccessToken".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_message_fn = js_sys::Reflect::get(&callbacks_obj, &"onMessage".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_group_message_fn = js_sys::Reflect::get(&callbacks_obj, &"onGroupMessage".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_group_joined_fn = js_sys::Reflect::get(&callbacks_obj, &"onGroupJoined".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_group_members_changed_fn = js_sys::Reflect::get(&callbacks_obj, &"onGroupMembersChanged".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_call_signal_fn = js_sys::Reflect::get(&callbacks_obj, &"onCallSignal".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_group_meeting_signal_fn = js_sys::Reflect::get(&callbacks_obj, &"onGroupMeetingSignal".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());
            let on_read_user_messages_upto_fn = js_sys::Reflect::get(&callbacks_obj, &"onReadUserMessagesUpto".into())
                .ok()
                .and_then(|v| v.dyn_into::<js_sys::Function>().ok());

            let token = Arc::new(Mutex::new(initial_token));
            let callbacks = Arc::new(WasmClientCallbacks {
                name,
                token: token.clone(),
                on_message_fn,
                on_group_message_fn,
                on_group_joined_fn,
                on_group_members_changed_fn,
                on_call_signal_fn,
                on_group_meeting_signal_fn,
                on_read_user_messages_upto_fn,
                get_access_token_fn,
            });

            let signal_state_obj = ["storageProviders", "storage"]
                .iter()
                .find_map(|name| get_sub_obj(&callbacks_obj, &[name]))
                .and_then(|s_obj| get_sub_obj(&s_obj, &["signalStateStorage"]));
            let signal_state = Arc::new(SignalStateStorage {
                js_load: signal_state_obj.as_ref().and_then(|o| get_js_fn(o, &["load"])),
                js_save: signal_state_obj.as_ref().and_then(|o| get_js_fn(o, &["save"])),
            });
            // A snapshot that fails to load is an error: silently starting fresh would
            // register a new device and orphan every existing session
            let key_stores = match signal_state.load().await? {
                Some(bytes) => MemoryKeyStores::from_snapshot(&bytes).await,
                None => MemoryKeyStores::new().await,
            }
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let key_stores = Arc::new(tokio::sync::RwLock::new(key_stores));
            let default_key_value = Arc::new(MemoryKeyValueStore::new());
            let default_group_messages = Arc::new(MemoryGroupMessageStore::new());
            let default_user_messages = Arc::new(MemoryUserMessageStore::new());
            let default_favourites = Arc::new(MemoryFavouriteMessageStore::new());
            let default_group_info = Arc::new(MemoryGroupInfoStore::new());
            let default_kp = Arc::new(MemoryMlsKeyPackageStorage::new());
            let default_gs = Arc::new(MemoryMlsGroupStateStorage::new());
            let default_psk = Arc::new(MemoryMlsPreSharedKeyStorage::new());

            let storage_obj = js_sys::Reflect::get(&callbacks_obj, &"storageProviders".into())
                .ok()
                .filter(|v| !v.is_null() && !v.is_undefined())
                .or_else(|| {
                    js_sys::Reflect::get(&callbacks_obj, &"storage".into())
                        .ok()
                        .filter(|v| !v.is_null() && !v.is_undefined())
                });

            let (
                key_value_store,
                group_messages_store,
                user_messages_store,
                favourite_messages_store,
                group_info_store,
                key_package_storage,
                group_state_storage,
                psk_storage,
            ): (
                Arc<dyn KeyValueStorage>,
                Arc<dyn GroupMessageStorage>,
                Arc<dyn UserMessageStorage>,
                Arc<dyn FavouriteMessageStorage>,
                Arc<dyn GroupInfoStorage>,
                Arc<dyn MlsKeyPackageStorage>,
                Arc<dyn MlsGroupStateStorage>,
                Arc<dyn MlsPreSharedKeyStorage>,
            ) = if let Some(ref s_obj) = storage_obj {
                let ums_obj = get_sub_obj(s_obj, &["userMessageStorage"]);
                let gms_obj = get_sub_obj(s_obj, &["groupMessageStorage"]);
                let gis_obj = get_sub_obj(s_obj, &["groupInfoStorage"]);
                let kvs_obj = get_sub_obj(s_obj, &["keyValueStorage"]);
                let kp_obj = get_sub_obj(s_obj, &["mlsKeyPackageStorage"]);
                let gs_obj = get_sub_obj(s_obj, &["mlsGroupStateStorage"]);
                let psk_obj = get_sub_obj(s_obj, &["mlsPreSharedKeyStorage"]);

                let ums: Arc<dyn UserMessageStorage> = Arc::new(JsUserMessageStorage {
                    js_add: ums_obj.as_ref().and_then(|o| get_js_fn(o, &["add"])),
                    js_get: ums_obj.as_ref().and_then(|o| get_js_fn(o, &["getLastMessagesOf", "get"])),
                    fallback: default_user_messages,
                });

                let gms: Arc<dyn GroupMessageStorage> = Arc::new(JsGroupMessageStorage {
                    js_add: gms_obj.as_ref().and_then(|o| get_js_fn(o, &["add"])),
                    js_get: gms_obj.as_ref().and_then(|o| get_js_fn(o, &["get"])),
                    js_get_last: gms_obj.as_ref().and_then(|o| get_js_fn(o, &["getLastMessageOfGroup"])),
                    js_delete_by_group: gms_obj.as_ref().and_then(|o| get_js_fn(o, &["deleteByGroupId"])),
                    js_update_cursor: gms_obj.as_ref().and_then(|o| get_js_fn(o, &["updateCursor"])),
                    fallback: default_group_messages,
                });

                let fms: Arc<dyn FavouriteMessageStorage> = Arc::new(JsFavouriteMessageStorage {
                    fallback: default_favourites,
                });

                let gis: Arc<dyn GroupInfoStorage> = Arc::new(JsGroupInfoStorage {
                    js_get_all: gis_obj.as_ref().and_then(|o| get_js_fn(o, &["getAll"])),
                    js_get: gis_obj.as_ref().and_then(|o| get_js_fn(o, &["get"])),
                    js_set: gis_obj.as_ref().and_then(|o| get_js_fn(o, &["set"])),
                    js_delete: gis_obj.as_ref().and_then(|o| get_js_fn(o, &["delete"])),
                    fallback: default_group_info,
                });

                let kvs: Arc<dyn KeyValueStorage> = Arc::new(JsKeyValueStorage {
                    js_get: kvs_obj.as_ref().and_then(|o| get_js_fn(o, &["get"])),
                    js_set: kvs_obj.as_ref().and_then(|o| get_js_fn(o, &["set"])),
                    js_update_last_received_message_id: kvs_obj.as_ref().and_then(|o| get_js_fn(o, &["updateLastReceivedMessageId"])),
                    fallback: default_key_value,
                });

                let kp: Arc<dyn MlsKeyPackageStorage> = Arc::new(JsMlsKeyPackageStorage {
                    js_insert: kp_obj.as_ref().and_then(|o| get_js_fn(o, &["insert"])),
                    js_delete: kp_obj.as_ref().and_then(|o| get_js_fn(o, &["delete"])),
                    js_get: kp_obj.as_ref().and_then(|o| get_js_fn(o, &["get"])),
                    fallback: default_kp,
                });

                let gs: Arc<dyn MlsGroupStateStorage> = Arc::new(JsMlsGroupStateStorage {
                    js_state: gs_obj.as_ref().and_then(|o| get_js_fn(o, &["state"])),
                    js_epoch: gs_obj.as_ref().and_then(|o| get_js_fn(o, &["epoch"])),
                    js_write: gs_obj.as_ref().and_then(|o| get_js_fn(o, &["write"])),
                    js_max_epoch_id: gs_obj.as_ref().and_then(|o| get_js_fn(o, &["maxEpochId"])),
                    fallback: default_gs,
                });

                let psk: Arc<dyn MlsPreSharedKeyStorage> = Arc::new(JsMlsPreSharedKeyStorage {
                    js_get: psk_obj.as_ref().and_then(|o| get_js_fn(o, &["get"])),
                    fallback: default_psk,
                });

                (kvs, gms, ums, fms, gis, kp, gs, psk)
            } else {
                (
                    default_key_value,
                    default_group_messages,
                    default_user_messages,
                    default_favourites,
                    default_group_info,
                    default_kp,
                    default_gs,
                    default_psk,
                )
            };

            let client = FireflyClientNode {
                key_stores,
                signal_state,
                key_value_store,
                group_messages_store,
                user_messages_store,
                favourite_messages_store,
                group_info_store,
                key_package_storage,
                group_state_storage,
                psk_storage,
                mls_client: Arc::new(tokio::sync::RwLock::new(None)),
                callbacks,
                token,
                firefly_base_url,
                firefly_base_ws_url,
                ws: Arc::new(tokio::sync::RwLock::new(None)),
                connection_state: Arc::new(tokio::sync::RwLock::new("Disconnected".to_string())),
                is_initialized: Arc::new(AtomicBool::new(false)),
                disposed: Arc::new(AtomicBool::new(false)),
                address_id: Arc::new(AtomicU64::new(0)),
                device_id: Arc::new(AtomicU32::new(1)),
                pending_requests: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
                next_request_id: Arc::new(AtomicU32::new(1)),
            };

            Ok(JsValue::from(client))
        })
    }

    #[wasm_bindgen(js_name = setAccessToken)]
    pub fn set_access_token(&self, token: String) {
        *self.token.lock().unwrap() = Some(token);
    }

    #[wasm_bindgen(js_name = checkSetup)]
    pub fn check_setup(&self) -> js_sys::Promise {
        let callbacks = self.callbacks.clone();
        let key_stores = self.key_stores.clone();
        let signal_state = self.signal_state.clone();
        let base_url = self.firefly_base_url.clone();
        let mls_client_holder = self.mls_client.clone();
        let address_id_atomic = self.address_id.clone();
        let device_id_atomic = self.device_id.clone();
        let group_info_store = self.group_info_store.clone();
        let group_messages_store = self.group_messages_store.clone();
        let key_value_store = self.key_value_store.clone();
        let key_package_storage = self.key_package_storage.clone();
        let group_state_storage = self.group_state_storage.clone();
        let psk_storage = self.psk_storage.clone();

        future_to_promise(async move {
            let token = callbacks
                .get_access_token()
                .await
                .ok_or_else(|| JsValue::from_str("Missing access token for check_setup"))?;

            // Register or fetch device address via /user/device
            let username = callbacks.name().to_string();
            let mut ks = key_stores.write().await;
            let identity = ks
                .identity_store
                .get_full_identity_key_pair()
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let address = firefly::Address {
                id: identity.id as u64,
                username: username.clone().into(),
                deviceId: if identity.id == 0 { 0 } else { identity.device_id as u32 },
                fcmToken: "".into(),
                ..Default::default()
            };

            let device_url = format!("{}/user/device", base_url);
            let proto_bytes = serialize_proto(&address)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let response = HTTP_CLIENT
                .post(&device_url)
                .bearer_auth(&token)
                .body(proto_bytes.to_vec())
                .send()
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if response.status().is_success() {
                if let Ok(bytes) = response.bytes().await {
                    if let Ok(resp_address) = deserialize_proto::<firefly::Address>(&bytes)
                        && u8::try_from(resp_address.deviceId)
                            .ok()
                            .is_some_and(|d| DeviceId::new(d).is_ok())
                    {
                        address_id_atomic.store(resp_address.id, Ordering::Relaxed);
                        device_id_atomic.store(resp_address.deviceId, Ordering::Relaxed);
                        let _ = ks
                            .identity_store
                            .update_registration_for_keypair(
                                resp_address.id as i64,
                                &resp_address.username,
                                resp_address.deviceId as u8,
                            )
                            .await;
                    }
                }
            }

            let address_id = address_id_atomic.load(Ordering::Relaxed);
            let device_id = device_id_atomic.load(Ordering::Relaxed) as u8;

            // Generate PreKeyBundle and upload if needed
            if let Ok(bundle) = ks.generate_prekey_bundle().await {
                let upload_url = format!("{}/user/preKeyBundles", base_url);
                let proto_bundle: firefly::PreKeyBundle<'static> = bundle.into();
                let entries = firefly::PreKeyBundleEntries {
                    entries: vec![firefly::PreKeyBundleEntry {
                        id: proto_bundle.preKeyId,
                        address: address_id,
                        bundle: Some(proto_bundle),
                        username: username.into(),
                        device_id: device_id as u32,
                    }],
                };
                if let Ok(proto_bytes) = serialize_proto(&entries) {
                    let _ = HTTP_CLIENT
                        .post(&upload_url)
                        .bearer_auth(&token)
                        .body(proto_bytes.to_vec())
                        .send()
                        .await;
                }
            }

            // Keep the registered identity and the prekeys just published
            signal_state.save(&ks).await;
            drop(ks);

            // Initialize MLS client
            let mls = FfiMlsClient::initialize_with_stores(
                device_id,
                address_id,
                callbacks.clone(),
                key_value_store.clone(),
                key_package_storage.clone(),
                group_state_storage.clone(),
                psk_storage.clone(),
                group_info_store.clone(),
                base_url.clone(),
            )
            .await
            .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let mls = Arc::new(mls);

            // Generate and upload MLS key packages
            let self_kp_store = MemorySelfGroupKeyPackageStore::new();
            let mut key_packages = firefly::GroupKeyPackages::default();
            for _ in 0..16 {
                let id = (js_sys::Math::random() * 32000.0) as i32;
                if let Ok(key_package) = mls.generate_key_package().await {
                    let _ = self_kp_store.set(id, &key_package).await;
                    key_packages.packages.push(firefly::GroupKeyPackage {
                        id,
                        package: key_package.into(),
                        address: address_id,
                        username: Default::default(),
                    });
                }
            }
            if !key_packages.packages.is_empty() {
                if let Ok(body) = serialize_proto(&key_packages) {
                    let kp_url = format!(
                        "{}/group/keyPackages?address={}&device_id={}",
                        base_url, address_id, device_id
                    );
                    let _ = HTTP_CLIENT
                        .post(&kp_url)
                        .bearer_auth(&token)
                        .body(body.to_vec())
                        .send()
                        .await;
                }
            }

            // Sync pending group invites if any
            let _ = join_groups_helper(
                &base_url,
                &token,
                address_id,
                device_id,
                &mls,
                &group_info_store,
                &group_messages_store,
                &key_value_store,
                &callbacks,
            ).await;

            *mls_client_holder.write().await = Some(mls);

            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = initializeWithRetrying)]
    pub fn initialize_with_retrying(&self) -> js_sys::Promise {
        let callbacks = self.callbacks.clone();
        let base_ws_url = self.firefly_base_ws_url.clone();
        let base_url = self.firefly_base_url.clone();
        let address_id_atomic = self.address_id.clone();
        let device_id_atomic = self.device_id.clone();
        let ws_holder = self.ws.clone();
        let state_holder = self.connection_state.clone();
        let is_initialized_atomic = self.is_initialized.clone();
        let _disposed_atomic = self.disposed.clone();
        let key_stores = self.key_stores.clone();
        let signal_state = self.signal_state.clone();
        let user_messages_store = self.user_messages_store.clone();
        let group_messages_store = self.group_messages_store.clone();
        let group_info_store = self.group_info_store.clone();
        let key_value_store = self.key_value_store.clone();
        let pending_requests = self.pending_requests.clone();
        let mls_holder = self.mls_client.clone();

        let base_url_msg = base_url.clone();
        let token_holder = self.token.clone();

        future_to_promise(async move {
            *state_holder.write().await = "Initializing".to_string();

            let token = callbacks
                .get_access_token()
                .await
                .unwrap_or_default();
            let address_id = address_id_atomic.load(Ordering::Relaxed);
            let device_id = device_id_atomic.load(Ordering::Relaxed);

            let ws_url = format!(
                "{}?uid={}&device_id={}&last_synced_upto=0&token={}",
                base_ws_url, address_id, device_id, encode_query_component(&token)
            );

            let ws = WebSocket::new(&ws_url)
                .map_err(|e| JsValue::from_str(&format!("{:?}", e)))?;
            ws.set_binary_type(BinaryType::Arraybuffer);

            // Wire onmessage
            let key_stores_clone = key_stores.clone();
            let signal_state_clone = signal_state.clone();
            let user_messages_store_clone = user_messages_store.clone();
            let group_messages_store_clone = group_messages_store.clone();
            let group_info_store_clone = group_info_store.clone();
            let key_value_store_clone = key_value_store.clone();
            let callbacks_clone = callbacks.clone();
            let pending_requests_clone = pending_requests.clone();
            let mls_holder_clone = mls_holder.clone();
            let b_url = base_url_msg.clone();
            let tok = token_holder.clone();
            let addr_id = address_id;

            let onmessage_callback = Closure::wrap(Box::new(move |e: MessageEvent| {
                if let Ok(ab) = e.data().dyn_into::<js_sys::ArrayBuffer>() {
                    let u8_array = js_sys::Uint8Array::new(&ab);
                    let bytes = u8_array.to_vec();

                    let ks = key_stores_clone.clone();
                    let signal_state = signal_state_clone.clone();
                    let ums = user_messages_store_clone.clone();
                    let gms = group_messages_store_clone.clone();
                    let gis = group_info_store_clone.clone();
                    let kvs = key_value_store_clone.clone();
                    let cb = callbacks_clone.clone();
                    let pr = pending_requests_clone.clone();
                    let mls = mls_holder_clone.clone();
                    let b_url = b_url.clone();
                    let tok = tok.clone();

                    wasm_bindgen_futures::spawn_local(async move {
                        if let Ok(server_msg) = deserialize_proto::<firefly::ServerMessage<'_>>(&bytes) {
                            match server_msg.message {
                                firefly::mod_ServerMessage::OneOfmessage::userMessage(um) => {
                                    // fromDeviceId is server/peer supplied: validate it (and
                                    // avoid `as u8` truncation) before taking the key-store lock.
                                    let Some(from_device_id) = u8::try_from(um.fromDeviceId)
                                        .ok()
                                        .and_then(|d| DeviceId::new(d).ok())
                                    else {
                                        log::warn!(
                                            "dropping user message {} from {}: invalid device id {}",
                                            um.id, um.fromUsername, um.fromDeviceId
                                        );
                                        return;
                                    };
                                    let mut ks_guard = ks.write().await;
                                    let other_addr = ProtocolAddress::new(
                                        um.fromUsername.to_string(),
                                        from_device_id,
                                    );
                                    if let Ok(decrypted) = ks_guard.decrypt(other_addr, um.text.to_vec(), um.type_pb as u8).await {
                                        signal_state.save(&ks_guard).await;
                                        // A message whose hash doesn't match its content could never
                                        // be verified if reported, so it is never shown (0: no hash).
                                        if um.hashValue != 0 && firefly_protos::message_hash(&decrypted) != um.hashValue {
                                            log::warn!("dropping user message {} from {}: hash does not match its content", um.id, um.fromUsername);
                                            return;
                                        }
                                        let message_type = deserialize_proto::<firefly::UserMessageInner>(&decrypted)
                                            .ok()
                                            .map(|inner| {
                                                if inner.message_type != 0 {
                                                    inner.message_type
                                                } else if let firefly::mod_UserMessageInner::OneOfmessage::messagePayload(ref p) = inner.message {
                                                    p.message_type
                                                } else {
                                                    0
                                                }
                                            })
                                            .unwrap_or(0);
                                        let _ = ums.add(um.id, &um.fromUsername, &decrypted, true, message_type).await;
                                        cb.on_message(UserMessage {
                                            id: um.id,
                                            other: um.fromUsername.to_string(),
                                            message: decrypted,
                                            sent_by_other: true,
                                            message_type,
                                        }).await;
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupMessage(gm) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        let grp_ident = gis.get(gm.groupId).await.map(|g| g.identifier).unwrap_or_default();
                                        if let Ok(group) = mls_guard.load_group(gm.groupId, grp_ident).await {
                                            let processed = group.process(gm.message.to_vec()).await;
                                            if matches!(processed, Ok(firefly_client::group::FireflyMlsReceivedMessage::Commit)) {
                                                let _ = group.save().await;
                                                sync_group_members(&group, &kvs, &cb).await;
                                            }
                                            if let Ok(firefly_client::group::FireflyMlsReceivedMessage::Message(decrypted)) = processed {
                                                let _ = group.save().await;
                                                if gm.hashValue != 0 && firefly_protos::message_hash(&decrypted.message) != gm.hashValue {
                                                    log::warn!("dropping group {} message {}: hash does not match its content", gm.groupId, gm.id);
                                                    return;
                                                }
                                                let inner_opt = deserialize_proto::<firefly::GroupMessageInner>(&decrypted.message).ok();
                                                let channel_id = inner_opt.as_ref().map(|inner| inner.channelId).unwrap_or(0);
                                                let message_type = inner_opt.as_ref().map(|inner| {
                                                    if inner.message_type != 0 {
                                                        inner.message_type
                                                    } else if let firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(ref p) = inner.message {
                                                        p.message_type
                                                    } else {
                                                        0
                                                    }
                                                }).unwrap_or(0);
                                                let _ = gms.add(gm.id, gm.groupId, channel_id, gm.epoch, &decrypted.sender, &decrypted.message, message_type).await;
                                                cb.on_group_message(GroupMessage {
                                                    id: gm.id,
                                                    group_id: gm.groupId,
                                                    by: decrypted.sender,
                                                    message: decrypted.message,
                                                    channel_id,
                                                    epoch: gm.epoch,
                                                    message_type,
                                                }).await;
                                            }
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupMessages(msgs) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        for gm in msgs.messages {
                                            let grp_ident = gis.get(gm.groupId).await.map(|g| g.identifier).unwrap_or_default();
                                            if let Ok(group) = mls_guard.load_group(gm.groupId, grp_ident).await {
                                                let processed = group.process(gm.message.to_vec()).await;
                                                if matches!(processed, Ok(firefly_client::group::FireflyMlsReceivedMessage::Commit)) {
                                                    let _ = group.save().await;
                                                    sync_group_members(&group, &kvs, &cb).await;
                                                }
                                                if let Ok(firefly_client::group::FireflyMlsReceivedMessage::Message(decrypted)) = processed {
                                                    let _ = group.save().await;
                                                    if gm.hashValue != 0 && firefly_protos::message_hash(&decrypted.message) != gm.hashValue {
                                                        log::warn!("dropping group {} message {}: hash does not match its content", gm.groupId, gm.id);
                                                        continue;
                                                    }
                                                    let inner_opt = deserialize_proto::<firefly::GroupMessageInner>(&decrypted.message).ok();
                                                    let channel_id = inner_opt.as_ref().map(|inner| inner.channelId).unwrap_or(0);
                                                    let message_type = inner_opt.as_ref().map(|inner| {
                                                        if inner.message_type != 0 {
                                                            inner.message_type
                                                        } else if let firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(ref p) = inner.message {
                                                            p.message_type
                                                        } else {
                                                            0
                                                        }
                                                    }).unwrap_or(0);
                                                    let _ = gms.add(gm.id, gm.groupId, channel_id, gm.epoch, &decrypted.sender, &decrypted.message, message_type).await;
                                                    cb.on_group_message(GroupMessage {
                                                        id: gm.id,
                                                        group_id: gm.groupId,
                                                        by: decrypted.sender,
                                                        message: decrypted.message,
                                                        channel_id,
                                                        epoch: gm.epoch,
                                                        message_type,
                                                    }).await;
                                                }
                                            }
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupInvite(invite) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        let group_id = invite.groupId;
                                        if let Ok(group) = mls_guard.join_group(group_id, invite.welcomeMessage.to_vec()).await {
                                            let _ = group.save().await;
                                            let cur_token = tok.lock().unwrap().clone().unwrap_or_default();
                                            let grp_url = format!("{}/group?id={}", b_url, group_id);
                                            if let Ok(resp) = HTTP_CLIENT.get(&grp_url).bearer_auth(&cur_token).send().await {
                                                if resp.status().is_success() {
                                                    if let Ok(b) = resp.bytes().await {
                                                        if let Ok(info) = deserialize_proto::<firefly::Group>(&b) {
                                                            let ident = group.group_identifier().await.unwrap_or_default();
                                                            let _ = gis.set(group_id, info.name.to_string(), info.description.to_string(), ident).await;
                                                            let _ = gms.update_cursor(invite.commitId, group_id, group.epoch().await as u32).await;
                                                        }
                                                    }
                                                }
                                            }
                                            let member_url = format!("{}/group/member?groupId={}&address={}", b_url, group_id, addr_id);
                                            let update = firefly::GroupMemberUpdate {
                                                group_id,
                                                last_epoch: group.epoch().await as u32,
                                                last_message_seen: invite.commitId,
                                            };
                                            if let Ok(body) = serialize_proto(&update) {
                                                let _ = HTTP_CLIENT.post(member_url).bearer_auth(&cur_token).body(body.to_vec()).send().await;
                                            }
                                            sync_group_members(&group, &kvs, &cb).await;
                                            cb.on_group_joined(group_id).await;
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupCommits(commits) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        for commit in commits.commits {
                                            let grp_ident = gis.get(commit.groupId).await.map(|g| g.identifier).unwrap_or_default();
                                            if let Ok(group) = mls_guard.load_group(commit.groupId, grp_ident).await {
                                                let _ = group.process(commit.commit.to_vec()).await;
                                                let _ = group.save().await;
                                                sync_group_members(&group, &kvs, &cb).await;
                                            }
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupJoinRequests(requests) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        for request in requests.requests {
                                            let grp_ident = gis.get(request.group_id).await.map(|g| g.identifier).unwrap_or_default();
                                            if let Ok(group) = mls_guard.load_group(request.group_id, grp_ident).await {
                                                if let Ok(id) = group.add_member(request.username.to_string(), 0).await {
                                                    let _ = gms.update_cursor(id, request.group_id, group.epoch().await as u32).await;
                                                    sync_group_members(&group, &kvs, &cb).await;
                                                }
                                            }
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupReAddRequests(requests) => {
                                    if let Some(mls_guard) = mls.read().await.as_ref() {
                                        for request in requests.requests {
                                            let grp_ident = gis.get(request.group_id).await.map(|g| g.identifier).unwrap_or_default();
                                            if let Ok(group) = mls_guard.load_group(request.group_id, grp_ident).await {
                                                // The server is untrusted: only re-add current members or users this
                                                // client saw leave through a stale-device cleanup (same gate as native).
                                                let decision = group.re_add_decision(&request.username).await;
                                                if !decision.is_allowed() {
                                                    log::warn!(
                                                        "refusing re-add of {} (address {}) into group {}: {:?}",
                                                        request.username, request.address_id, request.group_id, decision
                                                    );
                                                    continue;
                                                }
                                                let res = match group.re_add_member(request.username.to_string(), request.address_id).await {
                                                    Err(_) if decision == firefly_client::group::ReAddDecision::AllowedStaleDeparture => {
                                                        group.add_member(request.username.to_string(), 0).await
                                                    }
                                                    res => res,
                                                };
                                                if let Ok(id) = res {
                                                    let _ = gms.update_cursor(id, request.group_id, group.epoch().await as u32).await;
                                                    sync_group_members(&group, &kvs, &cb).await;
                                                }
                                            }
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::response(resp) => {
                                    let mut pr_guard = pr.write().await;
                                    if let Some(sender) = pr_guard.remove(&resp.id) {
                                        if let Ok(resp_bytes) = serialize_proto(&resp) {
                                            let _ = sender.send(resp_bytes.to_vec());
                                        }
                                    }
                                }
                                firefly::mod_ServerMessage::OneOfmessage::callSignal(sig) => {
                                    cb.on_call_signal(CallSignal {
                                        call_id: sig.call_id,
                                        sender_username: sig.sender_username.to_string(),
                                        receiver_username: sig.receiver_username.to_string(),
                                        signal_type: sig.type_pb as i32,
                                        sdp: sig.sdp.to_string(),
                                        candidate: sig.candidate.to_string(),
                                        sdp_m_line_index: sig.sdp_m_line_index,
                                        sdp_mid: sig.sdp_mid.to_string(),
                                        sender_device_id: sig.sender_device_id,
                                        reject_reason: sig.reject_reason as i32,
                                    }).await;
                                }
                                firefly::mod_ServerMessage::OneOfmessage::groupMeetingSignal(sig) => {
                                    cb.on_group_meeting_signal(GroupMeetingSignal {
                                        group_id: sig.group_id,
                                        channel_id: sig.channel_id,
                                        session_id: sig.session_id,
                                        signal_type: sig.type_pb as i32,
                                        username: sig.username.to_string(),
                                        cf_meeting_id: sig.cf_meeting_id.to_string(),
                                    }).await;
                                }
                                _ => {}
                            }
                        }
                    });
                }
            }) as Box<dyn FnMut(MessageEvent)>);

            ws.set_onmessage(Some(onmessage_callback.as_ref().unchecked_ref()));
            onmessage_callback.forget();

            let state_clone = state_holder.clone();
            let is_init_clone = is_initialized_atomic.clone();
            let onopen_callback = Closure::wrap(Box::new(move || {
                let st = state_clone.clone();
                let init = is_init_clone.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    *st.write().await = "Connected".to_string();
                    init.store(true, Ordering::Relaxed);
                });
            }) as Box<dyn FnMut()>);
            ws.set_onopen(Some(onopen_callback.as_ref().unchecked_ref()));
            onopen_callback.forget();

            let state_clone2 = state_holder.clone();
            let is_init_clone2 = is_initialized_atomic.clone();
            let onclose_callback = Closure::wrap(Box::new(move || {
                let st = state_clone2.clone();
                let init = is_init_clone2.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    *st.write().await = "Disconnected".to_string();
                    init.store(false, Ordering::Relaxed);
                });
            }) as Box<dyn FnMut()>);
            ws.set_onclose(Some(onclose_callback.as_ref().unchecked_ref()));
            onclose_callback.forget();

            *ws_holder.write().await = Some(ws);

            // Sync groups from server
            let groups_url = format!("{}/groups", base_url);
            if let Ok(resp) = HTTP_CLIENT.get(&groups_url).bearer_auth(&token).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if let Ok(groups) = deserialize_proto::<firefly::Groups<'_>>(&bytes) {
                            for g in groups.groups {
                                // The server only knows name and description; keep the MLS group
                                // identifier we stored on join, or the group can't be loaded again
                                let identifier = group_info_store.get(g.id).await.map(|info| info.identifier).unwrap_or_default();
                                let _ = group_info_store.set(g.id, g.name.to_string(), g.description.to_string(), identifier).await;
                            }
                        }
                    }
                }
            }

            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = isInitialized)]
    pub fn is_initialized(&self) -> bool {
        self.is_initialized.load(Ordering::Relaxed)
    }

    #[wasm_bindgen(js_name = getConnectionState)]
    pub fn get_connection_state(&self) -> String {
        let state = self.connection_state.clone();
        if let Ok(guard) = state.try_read() {
            guard.clone()
        } else {
            "Disconnected".to_string()
        }
    }

    #[wasm_bindgen]
    pub fn dispose(&self) -> js_sys::Promise {
        let ws_holder = self.ws.clone();
        let disposed = self.disposed.clone();
        let is_init = self.is_initialized.clone();

        future_to_promise(async move {
            disposed.store(true, Ordering::Relaxed);
            is_init.store(false, Ordering::Relaxed);
            if let Some(ws) = ws_holder.write().await.take() {
                let _ = ws.close();
            }
            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = encryptAndSend)]
    pub fn encrypt_and_send(&self, to: String, payload: Vec<u8>) -> js_sys::Promise {
        let key_stores = self.key_stores.clone();
        let signal_state = self.signal_state.clone();
        let user_messages_store = self.user_messages_store.clone();
        let ws_holder = self.ws.clone();
        let callbacks = self.callbacks.clone();
        let address_id_atomic = self.address_id.clone();
        let device_id_atomic = self.device_id.clone();
        let base_url = self.firefly_base_url.clone();
        let next_request_id = self.next_request_id.clone();

        future_to_promise(async move {
            let address_id = address_id_atomic.load(Ordering::Relaxed);
            let device_id = device_id_atomic.load(Ordering::Relaxed) as u8;
            let mut ks = key_stores.write().await;

            let mut other_addresses = ks.address_store.get(&to).await.unwrap_or_default();
            if other_addresses.is_empty() {
                let token = callbacks.get_access_token().await.unwrap_or_default();
                let url = format!("{}/user/preKeyBundles?other={}", base_url, encode_query_component(&to));
                if let Ok(resp) = HTTP_CLIENT.get(&url).bearer_auth(&token).send().await {
                    if resp.status().is_success() {
                        if let Ok(bytes) = resp.bytes().await {
                            if let Ok(entries) = deserialize_proto::<firefly::PreKeyBundleEntries>(&bytes) {
                                for entry in entries.entries {
                                    // Only accept bundles for the user we asked for; a
                                    // malicious server must not be able to inject extra
                                    // identities or devices under another name.
                                    if entry.username != to.as_str() {
                                        log::warn!(
                                            "rejecting prekey bundle for {} (requested {})",
                                            entry.username, to
                                        );
                                        continue;
                                    }
                                    let Some(entry_device_id) = u8::try_from(entry.device_id)
                                        .ok()
                                        .filter(|d| DeviceId::new(*d).is_ok())
                                    else {
                                        log::warn!(
                                            "rejecting prekey bundle for {}: invalid device id {}",
                                            to, entry.device_id
                                        );
                                        continue;
                                    };
                                    if let Some(bundle) = entry.bundle {
                                        let _ = ks.process_pre_key_bundle(entry.username.to_string(), bundle.into()).await;
                                        let _ = ks.address_store.add(entry.address, &entry.username, entry_device_id).await;
                                    }
                                }
                            }
                        }
                    }
                }
                other_addresses = ks.address_store.get(&to).await.unwrap_or_default();
            }

            let target_device_id = other_addresses.first().map(|a| a.device_id).unwrap_or(1);
            let target_address_id = other_addresses.first().map(|a| a.address_id).unwrap_or(0);

            let other_addr = ProtocolAddress::new(
                to.clone(),
                DeviceId::new(target_device_id).unwrap_or_else(|_| DeviceId::new(1).unwrap()),
            );
            let encrypted = ks
                .encrypt(other_addr, payload.clone())
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            // Persist the advanced ratchet before the ciphertext leaves this client
            signal_state.save(&ks).await;

            let msg_id = firefly_client::utils::get_current_timestamp_millis_since_epoch();

            let user_msg = firefly::UserMessage {
                id: msg_id,
                toId: target_address_id,
                fromId: address_id,
                text: encrypted.cipher_text.clone().into(),
                type_pb: encrypted.ty as u32,
                settings: 0,
                // So the recipient can check it and the server can verify it if it is reported.
                hashValue: firefly_protos::message_hash(&payload),
                fromUsername: callbacks.name().into(),
                fromDeviceId: device_id as u32,
            };

            let req_id = next_request_id.fetch_add(1, Ordering::Relaxed);
            let client_msg = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(firefly::Request {
                    id: req_id,
                    payload: firefly::mod_Request::OneOfpayload::uploadUserMessage(
                        firefly::UploadUserMessage {
                            messages: vec![user_msg],
                        },
                    ),
                }),
            };

            if let Ok(proto_bytes) = serialize_proto(&client_msg) {
                if let Some(ws) = ws_holder.read().await.as_ref() {
                    let _ = ws.send_with_u8_array(&proto_bytes);
                }
            }

            let inner_msg = deserialize_proto::<firefly::UserMessageInner>(&payload).ok();
            let message_type = inner_msg.as_ref().map(|inner| {
                inner.message_type | match &inner.message {
                    firefly::mod_UserMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                    _ => 0,
                }
            }).unwrap_or(0);

            let _ = user_messages_store.add(msg_id, &to, &payload, false, message_type).await;

            let res = JsUserMessage {
                id: msg_id as f64,
                other: to,
                message: payload,
                sent_by_other: false,
                message_type,
            };

            serde_wasm_bindgen::to_value(&res).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = encryptAndSendGroup)]
    pub fn encrypt_and_send_group(&self, group_id: f64, payload: Vec<u8>) -> js_sys::Promise {
        let mls_holder = self.mls_client.clone();
        let group_messages_store = self.group_messages_store.clone();
        let group_info_store = self.group_info_store.clone();
        let ws_holder = self.ws.clone();
        let callbacks = self.callbacks.clone();
        let pending_requests = self.pending_requests.clone();
        let next_request_id = self.next_request_id.clone();

        future_to_promise(async move {
            let gid = group_id as u64;
            let mls = mls_holder.read().await;
            let mls_client = mls.as_ref().ok_or_else(|| JsValue::from_str("MLS client uninitialized"))?;

            let grp_ident = group_info_store.get(gid).await.map(|g| g.identifier).unwrap_or_default();
            let group = mls_client
                .load_group(gid, grp_ident)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let encrypted = group
                .encrypt(payload.clone())
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let _ = group.save().await;

            let group_msg = firefly::GroupMessage {
                id: 0,
                groupId: gid,
                message: encrypted.into(),
                epoch: group.epoch().await as u32,
                // So members can check it and the server can verify it if it is reported.
                hashValue: firefly_protos::message_hash(&payload),
            };

            let req_id = next_request_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending_requests.write().await.insert(req_id, tx);

            let client_msg = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(firefly::Request {
                    id: req_id,
                    payload: firefly::mod_Request::OneOfpayload::uploadGroupMessage(group_msg),
                }),
            };

            if let Ok(proto_bytes) = serialize_proto(&client_msg) {
                if let Some(ws) = ws_holder.read().await.as_ref() {
                    let _ = ws.send_with_u8_array(&proto_bytes);
                }
            }

            let msg_id = match rx.await {
                Ok(resp_bytes) => {
                    if let Ok(resp) = deserialize_proto::<firefly::Response<'_>>(&resp_bytes) {
                        match resp.body {
                            firefly::mod_Response::OneOfbody::groupMessageUploaded(up) => up.id,
                            _ => firefly_client::utils::get_current_timestamp_millis_since_epoch(),
                        }
                    } else {
                        firefly_client::utils::get_current_timestamp_millis_since_epoch()
                    }
                }
                Err(_) => firefly_client::utils::get_current_timestamp_millis_since_epoch(),
            };

            let group_inner = deserialize_proto::<firefly::GroupMessageInner>(&payload).ok();
            let channel_id = group_inner.as_ref().map(|inner| inner.channelId).unwrap_or(0);
            let message_type = group_inner.as_ref().map(|inner| {
                inner.message_type | match &inner.message {
                    firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                    _ => 0,
                }
            }).unwrap_or(0);

            let _ = group_messages_store
                .add(msg_id, gid, channel_id, group.epoch().await as u32, callbacks.name(), &payload, message_type)
                .await;

            Ok(JsValue::from_f64(msg_id as f64))
        })
    }

    #[wasm_bindgen(js_name = createGroup)]
    pub fn create_group(&self, name: String, description: String, _settings: Option<u32>) -> js_sys::Promise {
        let mls_holder = self.mls_client.clone();
        let group_info_store = self.group_info_store.clone();

        future_to_promise(async move {
            let mls = mls_holder.read().await;
            let mls_client = mls.as_ref().ok_or_else(|| JsValue::from_str("MLS client uninitialized"))?;

            let group = mls_client
                .create_group(name.clone())
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            let gid = group.group_id();
            let _ = group_info_store.set(gid, name.clone(), description.clone(), group.group_identifier().await.unwrap_or_default()).await;

            let res = JsGroupInfo {
                id: gid as f64,
                name,
                description,
                pending: false,
                owner: mls_client.username().unwrap_or_default(),
                has_local_state: true,
            };

            serde_wasm_bindgen::to_value(&res).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = addGroupMember)]
    pub fn add_group_member(&self, group_id: f64, username: String, role_id: u32) -> js_sys::Promise {
        let mls_holder = self.mls_client.clone();
        let group_info_store = self.group_info_store.clone();
        let key_value_store = self.key_value_store.clone();
        let callbacks = self.callbacks.clone();

        future_to_promise(async move {
            let gid = group_id as u64;
            let mls = mls_holder.read().await;
            let mls_client = mls.as_ref().ok_or_else(|| JsValue::from_str("MLS client uninitialized"))?;

            let grp_ident = group_info_store.get(gid).await.map(|g| g.identifier).unwrap_or_default();
            let group = mls_client
                .load_group(gid, grp_ident)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            group
                .add_member(username, role_id)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            sync_group_members(&group, &key_value_store, &callbacks).await;

            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = kickGroupMember)]
    pub fn kick_group_member(&self, group_id: f64, username: String) -> js_sys::Promise {
        let mls_holder = self.mls_client.clone();
        let group_info_store = self.group_info_store.clone();
        let key_value_store = self.key_value_store.clone();
        let callbacks = self.callbacks.clone();

        future_to_promise(async move {
            let gid = group_id as u64;
            let mls = mls_holder.read().await;
            let mls_client = mls.as_ref().ok_or_else(|| JsValue::from_str("MLS client uninitialized"))?;

            let grp_ident = group_info_store.get(gid).await.map(|g| g.identifier).unwrap_or_default();
            let group = mls_client
                .load_group(gid, grp_ident)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            group
                .kick_member(username)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            sync_group_members(&group, &key_value_store, &callbacks).await;

            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = deleteGroup)]
    pub fn delete_group(&self, group_id: f64) -> js_sys::Promise {
        let group_info_store = self.group_info_store.clone();

        future_to_promise(async move {
            let gid = group_id as u64;
            let _ = group_info_store.delete(gid).await;
            Ok(JsValue::NULL)
        })
    }

    /// Reports a received message to the server's moderators. `kind`: 0 direct, 1 group.
    /// `other` is the other user of a direct chat (ignored for groups). `context_ids` are other
    /// messages of the chat to include (at most 10 are sent). Resolves to `{ reportId, proof }`
    /// (proof: 0 not checkable, 1 verified, 2 mismatch).
    #[wasm_bindgen(js_name = reportMessage)]
    #[allow(clippy::too_many_arguments)]
    pub fn report_message(
        &self,
        kind: u32,
        other: String,
        group_id: f64,
        message_id: f64,
        context_ids: Vec<f64>,
        reason: u32,
        comment: String,
    ) -> js_sys::Promise {
        let user_messages_store = self.user_messages_store.clone();
        let group_messages_store = self.group_messages_store.clone();
        let callbacks = self.callbacks.clone();
        let token = self.token.lock().ok().and_then(|t| t.clone());
        let base_url = self.firefly_base_url.clone();

        future_to_promise(async move {
            use firefly_client::message_reports::{self, MessageReportRequest, StoredMessage};
            let to_js = |e: anyhow::Error| JsValue::from_str(&e.to_string());
            let token = token.ok_or_else(|| JsValue::from_str("not signed in"))?;
            let me = callbacks.name().to_string();
            let request = MessageReportRequest {
                kind,
                other,
                group_id: group_id as u64,
                message_id: message_id as u64,
                context_ids: context_ids.into_iter().map(|id| id as u64).collect(),
                reason,
                comment,
            };
            let ids = message_reports::validate(&request, &me).map_err(to_js)?;

            // The stores page backwards from an id: the newest message before id + 1 is the one.
            let mut wanted = Vec::with_capacity(ids.len() + 1);
            wanted.push(request.message_id);
            wanted.extend(ids);
            let mut found = Vec::with_capacity(wanted.len());
            for id in wanted {
                let message = if kind == firefly_protos::MESSAGE_REPORT_KIND_GROUP {
                    group_messages_store
                        .get(request.group_id, id.saturating_add(1), 1)
                        .await
                        .map_err(to_js)?
                        .into_iter()
                        .find(|m| m.id == id)
                        .map(|m| StoredMessage {
                            id,
                            sent_by_other: m.by != me,
                            sender: m.by,
                            content: m.message,
                        })
                } else {
                    user_messages_store
                        .get_last_messages_of(&request.other, id.saturating_add(1) as i64, 1)
                        .await
                        .map_err(to_js)?
                        .into_iter()
                        .find(|m| m.id == id)
                        .map(|m| StoredMessage {
                            id,
                            sent_by_other: m.sent_by_other,
                            sender: if m.sent_by_other { request.other.clone() } else { me.clone() },
                            content: m.message,
                        })
                };
                found.push(message);
            }
            let mut found = found.into_iter();
            let reported = found
                .next()
                .flatten()
                .ok_or_else(|| JsValue::from_str("this message is not on this device"))?;
            let context: Vec<StoredMessage> = found.flatten().collect();

            let outcome =
                message_reports::send_report(&base_url, &token, &me, &request, reported, context)
                    .await
                    .map_err(to_js)?;
            let result = js_sys::Object::new();
            js_sys::Reflect::set(&result, &"reportId".into(), &JsValue::from_str(&outcome.report_id.to_string()))?;
            js_sys::Reflect::set(&result, &"proof".into(), &JsValue::from(outcome.proof))?;
            Ok(result.into())
        })
    }

    #[wasm_bindgen(js_name = createJoinLink)]
    pub fn create_join_link(&self, group_id: f64, expires_in_seconds: f64, max_uses: u32) -> js_sys::Promise {
        let ws_holder = self.ws.clone();
        let pending_requests = self.pending_requests.clone();
        let next_request_id = self.next_request_id.clone();

        future_to_promise(async move {
            let req_id = next_request_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending_requests.write().await.insert(req_id, tx);

            let client_msg = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(firefly::Request {
                    id: req_id,
                    payload: firefly::mod_Request::OneOfpayload::createJoinLink(
                        firefly::CreateJoinLinkRequest {
                            group_id: group_id as u64,
                            expires_in_seconds: expires_in_seconds as u64,
                            max_uses,
                        },
                    ),
                }),
            };

            let proto_bytes = serialize_proto(&client_msg)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(ws) = ws_holder.read().await.as_ref() {
                let _ = ws.send_with_u8_array(&proto_bytes);
            }

            let resp_bytes = rx.await
                .map_err(|_| JsValue::from_str("create_join_link request timed out or cancelled"))?;

            let response = deserialize_proto::<firefly::Response<'_>>(&resp_bytes)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(error) = response.error {
                return Err(JsValue::from_str(&format!("Server error: {} ({})", error.error, error.errorCode)));
            }

            match response.body {
                firefly::mod_Response::OneOfbody::createJoinLink(res) => Ok(JsValue::from_str(&res.token)),
                _ => Err(JsValue::from_str("Unexpected response from server")),
            }
        })
    }

    #[wasm_bindgen(js_name = joinViaLink)]
    pub fn join_via_link(&self, link_token: String) -> js_sys::Promise {
        let ws_holder = self.ws.clone();
        let pending_requests = self.pending_requests.clone();
        let next_request_id = self.next_request_id.clone();

        future_to_promise(async move {
            let req_id = next_request_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending_requests.write().await.insert(req_id, tx);

            let client_msg = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(firefly::Request {
                    id: req_id,
                    payload: firefly::mod_Request::OneOfpayload::joinViaLink(
                        firefly::JoinViaLinkRequest {
                            token: link_token.into(),
                        },
                    ),
                }),
            };

            let proto_bytes = serialize_proto(&client_msg)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(ws) = ws_holder.read().await.as_ref() {
                let _ = ws.send_with_u8_array(&proto_bytes);
            }

            let resp_bytes = rx.await
                .map_err(|_| JsValue::from_str("join_via_link request timed out or cancelled"))?;

            let response = deserialize_proto::<firefly::Response<'_>>(&resp_bytes)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(error) = response.error {
                return Err(JsValue::from_str(&format!("Server error: {} ({})", error.error, error.errorCode)));
            }

            match response.body {
                firefly::mod_Response::OneOfbody::joinViaLinkSuccess(_) => Ok(JsValue::NULL),
                _ => Err(JsValue::from_str("Unexpected response from server")),
            }
        })
    }

    #[wasm_bindgen(js_name = requestToJoin)]
    pub fn request_to_join(&self, group_id: f64) -> js_sys::Promise {
        let base_url = self.firefly_base_url.clone();
        let callbacks = self.callbacks.clone();
        let address_id = self.address_id.load(Ordering::Relaxed);
        let device_id = self.device_id.load(Ordering::Relaxed);

        future_to_promise(async move {
            let token = callbacks
                .get_access_token()
                .await
                .unwrap_or_default();
            let url = format!(
                "{}/group/reAdd?address={}&device_id={}&groupIds={}",
                base_url, address_id, device_id, group_id as u64
            );

            let resp = HTTP_CLIENT
                .post(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if resp.status().is_success() {
                Ok(JsValue::NULL)
            } else {
                Err(JsValue::from_str(&format!("Failed to request to join: {}", resp.status())))
            }
        })
    }

    #[wasm_bindgen(js_name = syncGroupJoinsAndReadds)]
    pub fn sync_group_joins_and_readds(&self, group_id: f64) -> js_sys::Promise {
        let base_url = self.firefly_base_url.clone();
        let callbacks = self.callbacks.clone();
        let address_id = self.address_id.load(Ordering::Relaxed);
        let device_id = self.device_id.load(Ordering::Relaxed) as u8;
        let mls_holder = self.mls_client.clone();
        let group_info_store = self.group_info_store.clone();
        let group_messages_store = self.group_messages_store.clone();
        let key_value_store = self.key_value_store.clone();

        future_to_promise(async move {
            let token = callbacks
                .get_access_token()
                .await
                .unwrap_or_default();

            if let Some(mls_guard) = mls_holder.read().await.as_ref() {
                let _ = join_groups_helper(
                    &base_url,
                    &token,
                    address_id,
                    device_id,
                    mls_guard,
                    &group_info_store,
                    &group_messages_store,
                    &key_value_store,
                    &callbacks,
                ).await;
            }

            if group_id > 0.0 {
                let url = format!(
                    "{}/group/reAdd?address={}&device_id={}&groupIds={}",
                    base_url, address_id, device_id, group_id as u64
                );
                let _ = HTTP_CLIENT
                    .post(&url)
                    .bearer_auth(&token)
                    .send()
                    .await;
            }

            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = loadAllGroups)]
    pub fn load_all_groups(&self) -> js_sys::Promise {
        let group_info_store = self.group_info_store.clone();
        let mls_holder = self.mls_client.clone();

        future_to_promise(async move {
            let mls = mls_holder.read().await;
            if let Some(mls_client) = mls.as_ref() {
                if let Ok(groups) = group_info_store.get_all().await {
                    for g in groups {
                        let _ = mls_client.load_group(g.id, g.identifier).await;
                    }
                }
            }
            Ok(JsValue::NULL)
        })
    }

    #[wasm_bindgen(js_name = getGroupInfos)]
    pub fn get_group_infos(&self) -> js_sys::Promise {
        let group_info_store = self.group_info_store.clone();
        let callbacks = self.callbacks.clone();

        future_to_promise(async move {
            let groups = group_info_store
                .get_all()
                .await
                .unwrap_or_default();
            let js_groups: Vec<JsGroupInfo> = groups
                .into_iter()
                .map(|g: GroupInfo| JsGroupInfo {
                    id: g.id as f64,
                    name: g.name,
                    description: g.description,
                    pending: false,
                    owner: callbacks.name().to_string(),
                    has_local_state: true,
                })
                .collect();

            serde_wasm_bindgen::to_value(&js_groups).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getGroupMessages)]
    pub fn get_group_messages(
        &self,
        group_id: f64,
        start_before: f64,
        limit: u32,
    ) -> js_sys::Promise {
        let group_messages_store = self.group_messages_store.clone();
        let mls = self.mls_client.clone();
        let groups = self.group_info_store.clone();

        future_to_promise(async move {
            let client = mls
                .read()
                .await
                .clone()
                .ok_or_else(|| JsValue::from_str("MLS client not initialized"))?;
            let info = groups
                .get(group_id as u64)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let group = client
                .load_group(group_id as u64, info.identifier)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let messages = group_messages_store
                .get(group_id as u64, start_before as u64, limit)
                .await
                .unwrap_or_default();

            let mut visible = Vec::new();
            for message in messages {
                if group
                    .can_see_message(message.channel_id)
                    .await
                    .map_err(|e| JsValue::from_str(&e.to_string()))?
                {
                    visible.push(message);
                }
            }

            let js_messages: Vec<JsGroupMessage> = visible
                .into_iter()
                .map(|m: GroupMessage| JsGroupMessage {
                    id: m.id as f64,
                    group_id: m.group_id as f64,
                    by: m.by,
                    message: m.message,
                    channel_id: m.channel_id,
                    epoch: m.epoch,
                    message_type: m.message_type,
                })
                .collect();

            serde_wasm_bindgen::to_value(&js_messages)
                .map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getPinnedGroupMessages)]
    pub fn get_pinned_group_messages(&self, group_id: f64) -> js_sys::Promise {
        let group_messages_store = self.group_messages_store.clone();
        let mls = self.mls_client.clone();
        let groups = self.group_info_store.clone();

        future_to_promise(async move {
            let client = mls
                .read()
                .await
                .clone()
                .ok_or_else(|| JsValue::from_str("MLS client not initialized"))?;
            let info = groups
                .get(group_id as u64)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let group = client
                .load_group(group_id as u64, info.identifier)
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let messages = group_messages_store
                .get_pinned_messages(group_id as u64)
                .await
                .unwrap_or_default();

            let mut visible = Vec::new();
            for message in messages {
                if group
                    .can_see_message(message.channel_id)
                    .await
                    .map_err(|e| JsValue::from_str(&e.to_string()))?
                {
                    visible.push(message);
                }
            }

            let js_messages: Vec<JsGroupMessage> = visible
                .into_iter()
                .map(|m: GroupMessage| JsGroupMessage {
                    id: m.id as f64,
                    group_id: m.group_id as f64,
                    by: m.by,
                    message: m.message,
                    channel_id: m.channel_id,
                    epoch: m.epoch,
                    message_type: m.message_type,
                })
                .collect();

            serde_wasm_bindgen::to_value(&js_messages)
                .map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getPinnedUserMessages)]
    pub fn get_pinned_user_messages(&self, other: String) -> js_sys::Promise {
        let user_messages_store = self.user_messages_store.clone();

        future_to_promise(async move {
            let messages = user_messages_store
                .get_pinned_messages_of(&other)
                .await
                .unwrap_or_default();

            let js_messages: Vec<JsUserMessage> = messages
                .into_iter()
                .map(|m: UserMessage| JsUserMessage {
                    id: m.id as f64,
                    other: m.other,
                    message: m.message,
                    sent_by_other: m.sent_by_other,
                    message_type: m.message_type,
                })
                .collect();

            serde_wasm_bindgen::to_value(&js_messages).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getOnlineStatus)]
    pub fn get_online_status(&self, usernames: Vec<String>) -> js_sys::Promise {
        let ws_holder = self.ws.clone();
        let pending_requests = self.pending_requests.clone();
        let next_request_id = self.next_request_id.clone();

        future_to_promise(async move {
            if usernames.is_empty() {
                return serde_wasm_bindgen::to_value(&Vec::<String>::new()).map_err(|e| JsValue::from_str(&e.to_string()));
            }

            let req_id = next_request_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = tokio::sync::oneshot::channel();
            pending_requests.write().await.insert(req_id, tx);

            let client_msg = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(firefly::Request {
                    id: req_id,
                    payload: firefly::mod_Request::OneOfpayload::userOnlineStatus(
                        firefly::UserOnlineStatusRequest {
                            usernames: usernames.iter().map(|s| std::borrow::Cow::Borrowed(s.as_str())).collect(),
                        },
                    ),
                }),
            };

            let proto_bytes = serialize_proto(&client_msg)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(ws) = ws_holder.read().await.as_ref() {
                let _ = ws.send_with_u8_array(&proto_bytes);
            }

            let resp_bytes = rx.await
                .map_err(|_| JsValue::from_str("get_online_status request timed out or cancelled"))?;

            let response = deserialize_proto::<firefly::Response<'_>>(&resp_bytes)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;

            if let Some(error) = response.error {
                return Err(JsValue::from_str(&format!("Server error: {} ({})", error.error, error.errorCode)));
            }

            match response.body {
                firefly::mod_Response::OneOfbody::userOnlineStatus(res) => {
                    let mut online_users = Vec::new();
                    for (i, username) in usernames.iter().enumerate() {
                        if i >= 32 {
                            break;
                        }
                        if (res.online_bits & (1 << i)) != 0 {
                            online_users.push(username.clone());
                        }
                    }
                    serde_wasm_bindgen::to_value(&online_users).map_err(|e| JsValue::from_str(&e.to_string()))
                }
                _ => Err(JsValue::from_str("Unexpected response body for userOnlineStatus")),
            }
        })
    }

    #[wasm_bindgen(js_name = readUserMessagesUpto)]
    pub fn read_user_messages_upto(&self, _other: String, _upto_message_id: f64) -> js_sys::Promise {
        future_to_promise(async move { Ok(JsValue::NULL) })
    }

    #[wasm_bindgen(js_name = uploadFcmToken)]
    pub fn upload_fcm_token(&self, _token: Option<String>) -> js_sys::Promise {
        future_to_promise(async move { Ok(JsValue::NULL) })
    }

    #[wasm_bindgen(js_name = getConversations)]
    pub fn get_conversations(&self, _token: String) -> js_sys::Promise {
        future_to_promise(async move {
            let list: Vec<JsConversation> = Vec::new();
            serde_wasm_bindgen::to_value(&list).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getGroupExtension)]
    pub fn get_group_extension(&self, group_id: f64) -> js_sys::Promise {
        let mls = self.mls_client.clone();
        let groups = self.group_info_store.clone();
        future_to_promise(async move {
            let client = mls.read().await.clone()
                .ok_or_else(|| JsValue::from_str("MLS client not initialized"))?;
            let info = groups.get(group_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let group = client.load_group(group_id as u64, info.identifier).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let extension = group.extension().await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(js_sys::Uint8Array::from(extension.as_slice()).into())
        })
    }

    /// Signs a device proof `payload` (it must start with "gopala-monitor-v1\n") with this
    /// device's MLS signature key for the group: `{ credential, signature }`, both Uint8Array.
    #[wasm_bindgen(js_name = signDeviceProof)]
    pub fn sign_device_proof(&self, group_id: f64, payload: Vec<u8>) -> js_sys::Promise {
        let mls = self.mls_client.clone();
        let groups = self.group_info_store.clone();
        future_to_promise(async move {
            if !firefly_core::device_proof::has_prefix(&payload) {
                return Err(JsValue::from_str("device proof payload must start with the device proof prefix"));
            }
            let client = mls.read().await.clone()
                .ok_or_else(|| JsValue::from_str("MLS client not initialized"))?;
            let info = groups.get(group_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let group = client.load_group(group_id as u64, info.identifier).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let proof = group.sign_device_proof(&client.identity(), &payload).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let obj = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&obj, &"credential".into(), &js_sys::Uint8Array::from(proof.credential.as_slice()));
            let _ = js_sys::Reflect::set(&obj, &"signature".into(), &js_sys::Uint8Array::from(proof.signature.as_slice()));
            Ok(obj.into())
        })
    }

    /// Whether `signature` over the device proof `payload` was made by the device whose leaf key
    /// is `credential`, a leaf of `username` in the group's current roster.
    #[wasm_bindgen(js_name = verifyDeviceProof)]
    pub fn verify_device_proof(&self, group_id: f64, username: String, credential: Vec<u8>, payload: Vec<u8>, signature: Vec<u8>) -> js_sys::Promise {
        let mls = self.mls_client.clone();
        let groups = self.group_info_store.clone();
        future_to_promise(async move {
            let client = mls.read().await.clone()
                .ok_or_else(|| JsValue::from_str("MLS client not initialized"))?;
            let info = groups.get(group_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let group = client.load_group(group_id as u64, info.identifier).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(group.verify_device_proof(&username, &credential, &payload, &signature).await))
        })
    }

    #[wasm_bindgen(js_name = exportGroupMeetingKey)]
    pub fn export_group_meeting_key(&self, _group_id: f64) -> js_sys::Promise {
        future_to_promise(async move {
            let empty: Vec<u8> = Vec::new();
            serde_wasm_bindgen::to_value(&empty).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = addFavourite)]
    pub fn add_favourite(&self, favourite: JsValue) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let js_fav: JsFavouriteMessage = serde_wasm_bindgen::from_value(favourite)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let fav: FavouriteMessage = js_fav.into();
            let id = store.add(fav).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_f64(id as f64))
        })
    }

    #[wasm_bindgen(js_name = addFavorite)]
    pub fn add_favorite(&self, favorite: JsValue) -> js_sys::Promise {
        self.add_favourite(favorite)
    }

    #[wasm_bindgen(js_name = removeUserFavourite)]
    pub fn remove_user_favourite(&self, other: String, message_id: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let res = store.remove_user_favourite(&other, message_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(res))
        })
    }

    #[wasm_bindgen(js_name = removeUserFavorite)]
    pub fn remove_user_favorite(&self, other: String, message_id: f64) -> js_sys::Promise {
        self.remove_user_favourite(other, message_id)
    }

    #[wasm_bindgen(js_name = removeGroupFavourite)]
    pub fn remove_group_favourite(&self, group_id: f64, message_id: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let res = store.remove_group_favourite(group_id as u64, message_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(res))
        })
    }

    #[wasm_bindgen(js_name = removeGroupFavorite)]
    pub fn remove_group_favorite(&self, group_id: f64, message_id: f64) -> js_sys::Promise {
        self.remove_group_favourite(group_id, message_id)
    }

    #[wasm_bindgen(js_name = removeFavouriteById)]
    pub fn remove_favourite_by_id(&self, favourite_id: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let res = store.remove_by_id(favourite_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(res))
        })
    }

    #[wasm_bindgen(js_name = removeFavoriteById)]
    pub fn remove_favorite_by_id(&self, favorite_id: f64) -> js_sys::Promise {
        self.remove_favourite_by_id(favorite_id)
    }

    #[wasm_bindgen(js_name = isUserFavourite)]
    pub fn is_user_favourite(&self, other: String, message_id: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let res = store.is_user_favourite(&other, message_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(res))
        })
    }

    #[wasm_bindgen(js_name = isUserFavorite)]
    pub fn is_user_favorite(&self, other: String, message_id: f64) -> js_sys::Promise {
        self.is_user_favourite(other, message_id)
    }

    #[wasm_bindgen(js_name = isGroupFavourite)]
    pub fn is_group_favourite(&self, group_id: f64, message_id: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let res = store.is_group_favourite(group_id as u64, message_id as u64).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            Ok(JsValue::from_bool(res))
        })
    }

    #[wasm_bindgen(js_name = isGroupFavorite)]
    pub fn is_group_favorite(&self, group_id: f64, message_id: f64) -> js_sys::Promise {
        self.is_group_favourite(group_id, message_id)
    }

    #[wasm_bindgen(js_name = getFavourites)]
    pub fn get_favourites(&self, limit: f64, offset: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let list = store.get_all(limit as u32, offset as u32).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let js_list: Vec<JsFavouriteMessage> = list.into_iter().map(Into::into).collect();
            serde_wasm_bindgen::to_value(&js_list).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getFavorites)]
    pub fn get_favorites(&self, limit: f64, offset: f64) -> js_sys::Promise {
        self.get_favourites(limit, offset)
    }

    #[wasm_bindgen(js_name = getUserFavourites)]
    pub fn get_user_favourites(&self, other: Option<String>, limit: f64, offset: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let list = store.get_user_favourites(other.as_deref(), limit as u32, offset as u32).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let js_list: Vec<JsFavouriteMessage> = list.into_iter().map(Into::into).collect();
            serde_wasm_bindgen::to_value(&js_list).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getUserFavorites)]
    pub fn get_user_favorites(&self, other: Option<String>, limit: f64, offset: f64) -> js_sys::Promise {
        self.get_user_favourites(other, limit, offset)
    }

    #[wasm_bindgen(js_name = getGroupFavourites)]
    pub fn get_group_favourites(&self, group_id: Option<f64>, channel_id: Option<f64>, limit: f64, offset: f64) -> js_sys::Promise {
        let store = self.favourite_messages_store.clone();
        future_to_promise(async move {
            let list = store.get_group_favourites(group_id.map(|g| g as u64), channel_id.map(|c| c as u32), limit as u32, offset as u32).await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            let js_list: Vec<JsFavouriteMessage> = list.into_iter().map(Into::into).collect();
            serde_wasm_bindgen::to_value(&js_list).map_err(|e| JsValue::from_str(&e.to_string()))
        })
    }

    #[wasm_bindgen(js_name = getGroupFavorites)]
    pub fn get_group_favorites(&self, group_id: Option<f64>, channel_id: Option<f64>, limit: f64, offset: f64) -> js_sys::Promise {
        self.get_group_favourites(group_id, channel_id, limit, offset)
    }
}
