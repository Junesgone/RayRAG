//! WeCom (Enterprise WeChat) channel adapter
//! (RAGFlow `api/channels/wecom/channel.py`).
//!
//! Webhook mode implements the full WeCom callback contract without the
//! `wechatpy` dependency:
//! - URL verification `GET ?msg_signature&timestamp&nonce&echostr` (decrypt echo)
//! - encrypted event `POST` body `<xml><Encrypt>...</Encrypt></xml>`
//! - `msg_signature = sha1(sort(token, timestamp, nonce, encrypt))`
//! - AES-256-CBC (EncodingAESKey, 43 chars) with WeChat's
//!   random(16) + length(4 BE) + msg + corp_id framing and PKCS#7 (32-byte) pad
//! - outbound `gettoken` + `message/send` with token caching / expiry refresh
//!
//! `connection_type: "websocket"` (WeCom AI bot) is validated at build time but
//! requires a WebSocket transport that this build does not bundle; sends fail
//! with a clear error instead of silently dropping.

use super::common::{
    InboundHttp, InboundReply, constant_time_eq, credential_str, credential_u64, http_client,
    inbound_error, retry_attempts, sha1_hex, timeout_secs, with_retry,
};
use crate::channels::{
    Channel, HandlerSlot, IncomingMessage, MessageHandler, OutgoingMessage,
};
use aes::Aes256;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use anyhow::{Context, bail};
use async_trait::async_trait;
use axum::http::StatusCode;
use base64::Engine as _;
use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

const DEFAULT_BASE_URL: &str = "https://qyapi.weixin.qq.com/cgi-bin";
const TOKEN_TTL_SECS: u64 = 7_000;

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Extract the text content of the first `<name>...</name>` element.
pub fn xml_field(xml: &str, name: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut current = String::new();
    let mut value = String::new();
    let mut found = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                current = String::from_utf8_lossy(element.name().as_ref()).to_string();
                if current == name {
                    value.clear();
                }
            }
            Ok(Event::Text(text)) => {
                if current == name
                    && let Ok(unescaped) = text.unescape()
                {
                    value.push_str(&unescaped);
                }
            }
            Ok(Event::CData(data)) => {
                if current == name {
                    value.push_str(&String::from_utf8_lossy(&data.into_inner()));
                }
            }
            Ok(Event::End(element)) => {
                let tag = String::from_utf8_lossy(element.name().as_ref()).to_string();
                if tag == name {
                    found = true;
                    break;
                }
                current.clear();
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    found.then_some(value)
}

/// Decode a 43-char WeCom EncodingAESKey into (AES key, IV).
fn decode_aes_key(aes_key: &str) -> anyhow::Result<([u8; 32], [u8; 16])> {
    if aes_key.len() != 43 {
        bail!(
            "wecom aes_key (EncodingAESKey) must be 43 characters, got {}",
            aes_key.len()
        );
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(format!("{aes_key}="))
        .context("wecom aes_key is not valid base64")?;
    if decoded.len() != 32 {
        bail!("wecom aes_key must decode to 32 bytes, got {}", decoded.len());
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&decoded);
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&decoded[..16]);
    Ok((key, iv))
}

fn aes_cbc_decrypt(key: &[u8; 32], iv: &[u8; 16], ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        bail!("wecom ciphertext length must be a non-zero multiple of 16");
    }
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let mut output = Vec::with_capacity(ciphertext.len());
    let mut previous = *iv;
    for chunk in ciphertext.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for (index, byte) in block.iter_mut().enumerate() {
            *byte ^= previous[index];
        }
        output.extend_from_slice(&block);
        previous.copy_from_slice(chunk);
    }
    Ok(output)
}

fn aes_cbc_encrypt(key: &[u8; 32], iv: &[u8; 16], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    if plaintext.is_empty() || plaintext.len() % 16 != 0 {
        bail!("wecom plaintext length must be a non-zero multiple of 16");
    }
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let mut output = Vec::with_capacity(plaintext.len());
    let mut previous = *iv;
    for chunk in plaintext.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        for (index, byte) in block.iter_mut().enumerate() {
            *byte ^= previous[index];
        }
        cipher.encrypt_block(&mut block);
        output.extend_from_slice(&block);
        previous.copy_from_slice(&block);
    }
    Ok(output)
}

fn pkcs7_pad(data: &[u8], block_size: usize) -> Vec<u8> {
    let padding = block_size - (data.len() % block_size);
    let mut output = data.to_vec();
    output.extend(std::iter::repeat_n(padding as u8, padding));
    output
}

fn pkcs7_unpad(data: &[u8]) -> anyhow::Result<&[u8]> {
    let Some(&last) = data.last() else {
        bail!("wecom plaintext is empty");
    };
    let padding = last as usize;
    if padding == 0 || padding > 32 || padding > data.len() {
        bail!("wecom plaintext has invalid PKCS#7 padding");
    }
    if !data[data.len() - padding..]
        .iter()
        .all(|byte| *byte as usize == padding)
    {
        bail!("wecom plaintext has inconsistent PKCS#7 padding");
    }
    Ok(&data[..data.len() - padding])
}

/// WeCom callback signature: sha1 of sorted [token, timestamp, nonce, encrypt].
pub fn compute_signature(token: &str, timestamp: &str, nonce: &str, encrypt: &str) -> String {
    let mut parts = [token, timestamp, nonce, encrypt];
    parts.sort_unstable();
    let mut joined = String::new();
    for part in parts {
        joined.push_str(part);
    }
    sha1_hex(joined.as_bytes())
}

/// Encrypt one WeCom message with the `random(16) + len(4) + msg + corp_id`
/// framing (used by tests and for symmetric verification).
pub fn encrypt_wecom_message(
    aes_key: &str,
    corp_id: &str,
    random16: &[u8; 16],
    message: &str,
) -> anyhow::Result<String> {
    let (key, iv) = decode_aes_key(aes_key)?;
    let mut plaintext = Vec::with_capacity(20 + message.len() + corp_id.len() + 32);
    plaintext.extend_from_slice(random16);
    plaintext.extend_from_slice(&(message.len() as u32).to_be_bytes());
    plaintext.extend_from_slice(message.as_bytes());
    plaintext.extend_from_slice(corp_id.as_bytes());
    let padded = pkcs7_pad(&plaintext, 32);
    let encrypted = aes_cbc_encrypt(&key, &iv, &padded)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

pub struct WeComChannel {
    account_id: String,
    connection_type: String,
    corp_id: String,
    agent_id: u64,
    secret: String,
    token: String,
    aes_key: String,
    base_url: String,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    started: AtomicBool,
    access_token: Mutex<Option<(String, Instant)>>,
}

impl WeComChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let connection_type = credential_str(cfg, &["connection_type"])
            .unwrap_or_else(|| "webhook".to_string())
            .to_lowercase();
        let secret = credential_str(cfg, &["secret"]).ok_or_else(|| {
            anyhow::anyhow!("wecom account '{account_id}' missing required fields: [\"secret\"]")
        })?;
        let base_url = credential_str(cfg, &["base_url", "api_base_url"])
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let timeout = timeout_secs(cfg, 30);
        let mut corp_id = String::new();
        let mut agent_id = 0u64;
        let mut token = String::new();
        let mut aes_key = String::new();
        if connection_type == "websocket" {
            if credential_str(cfg, &["bot_id"]).is_none() {
                bail!(
                    "wecom account '{account_id}' missing required fields: [\"bot_id\", \"secret\"]"
                );
            }
        } else {
            corp_id = credential_str(cfg, &["corp_id", "corpid"]).ok_or_else(|| {
                anyhow::anyhow!(
                    "wecom account '{account_id}' missing required fields: [\"corp_id\", \"agent_id\", \"secret\", \"token\", \"aes_key\"]"
                )
            })?;
            agent_id = credential_u64(cfg, &["agent_id"]).ok_or_else(|| {
                anyhow::anyhow!("wecom account '{account_id}' agent_id must be int")
            })?;
            token = credential_str(cfg, &["token"]).ok_or_else(|| {
                anyhow::anyhow!(
                    "wecom account '{account_id}' missing required fields: [\"corp_id\", \"agent_id\", \"secret\", \"token\", \"aes_key\"]"
                )
            })?;
            aes_key = credential_str(cfg, &["aes_key", "encoding_aes_key"]).ok_or_else(|| {
                anyhow::anyhow!(
                    "wecom account '{account_id}' missing required fields: [\"corp_id\", \"agent_id\", \"secret\", \"token\", \"aes_key\"]"
                )
            })?;
            if aes_key.len() != 43 {
                bail!(
                    "wecom account '{account_id}' aes_key (EncodingAESKey) must be 43 characters, got {}",
                    aes_key.len()
                );
            }
        }
        Ok(Self {
            account_id: account_id.to_string(),
            connection_type,
            corp_id,
            agent_id,
            secret,
            token,
            aes_key,
            base_url,
            attempts: retry_attempts(cfg),
            client: http_client(timeout),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
            access_token: Mutex::new(None),
        })
    }

    fn decrypt_payload(&self, encrypted: &str) -> anyhow::Result<(String, String)> {
        let (key, iv) = decode_aes_key(&self.aes_key)?;
        let ciphertext = base64::engine::general_purpose::STANDARD
            .decode(encrypted.trim())
            .context("wecom encrypted payload is not valid base64")?;
        let decrypted = aes_cbc_decrypt(&key, &iv, &ciphertext)?;
        let plaintext = pkcs7_unpad(&decrypted)?;
        if plaintext.len() < 20 {
            bail!("wecom decrypted payload is too short");
        }
        let message_len = u32::from_be_bytes([
            plaintext[16],
            plaintext[17],
            plaintext[18],
            plaintext[19],
        ]) as usize;
        if message_len > plaintext.len() - 20 {
            bail!("wecom decrypted payload length prefix exceeds body");
        }
        let message = String::from_utf8(plaintext[20..20 + message_len].to_vec())
            .context("wecom message is not valid UTF-8")?;
        let receive_id = String::from_utf8_lossy(&plaintext[20 + message_len..]).to_string();
        if !self.corp_id.is_empty()
            && !receive_id.is_empty()
            && receive_id != self.corp_id
        {
            bail!(
                "wecom corp_id mismatch: expected '{}', got '{}'",
                self.corp_id,
                receive_id
            );
        }
        Ok((message, receive_id))
    }

    async fn handle_message_xml(&self, xml: &str) {
        let msg_type = xml_field(xml, "MsgType").unwrap_or_default();
        if msg_type != "text" {
            debug!(
                "[wecom:{}] ignoring inbound msg_type={msg_type}",
                self.account_id
            );
            return;
        }
        let from_user = xml_field(xml, "FromUserName").unwrap_or_default();
        let content = xml_field(xml, "Content").unwrap_or_default();
        let msg_id = xml_field(xml, "MsgId").unwrap_or_default();
        if from_user.is_empty() || content.trim().is_empty() {
            return;
        }
        let incoming = IncomingMessage {
            channel: "wecom".to_string(),
            account_id: self.account_id.clone(),
            chat_id: from_user.clone(),
            chat_type: "p2p".to_string(),
            message_id: msg_id,
            sender_id: from_user,
            text: content,
            mentions: Vec::new(),
            media: Vec::new(),
            raw: Some(json!({ "xml": xml })),
        };
        self.dispatch(incoming).await;
    }

    async fn access_token(&self) -> anyhow::Result<String> {
        if let Ok(cache) = self.access_token.lock()
            && let Some((token, issued_at)) = &*cache
            && issued_at.elapsed() < Duration::from_secs(TOKEN_TTL_SECS)
        {
            return Ok(token.clone());
        }
        let url = format!("{}/gettoken", self.base_url.trim_end_matches('/'));
        let client = self.client.clone();
        let corp_id = self.corp_id.clone();
        let secret = self.secret.clone();
        let attempts = self.attempts;
        let response: Value = with_retry(attempts, 200, || {
            let client = client.clone();
            let url = url.clone();
            let corp_id = corp_id.clone();
            let secret = secret.clone();
            async move {
                let response = client
                    .get(&url)
                    .query(&[("corpid", corp_id), ("corpsecret", secret)])
                    .send()
                    .await
                    .context("wecom gettoken transport error")?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!("wecom gettoken failed: HTTP {status} {text}");
                }
                serde_json::from_str::<Value>(&text).context("wecom gettoken invalid JSON")
            }
        })
        .await?;
        let errcode = response.get("errcode").and_then(|value| value.as_i64()).unwrap_or(0);
        if errcode != 0 {
            anyhow::bail!("wecom gettoken failed: {response}");
        }
        let token = response
            .get("access_token")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            anyhow::bail!("wecom gettoken returned no access_token");
        }
        if let Ok(mut cache) = self.access_token.lock() {
            *cache = Some((token.clone(), Instant::now()));
        }
        Ok(token)
    }

    async fn send_message(&self, message: &OutgoingMessage, markdown: bool) -> anyhow::Result<()> {
        if self.connection_type == "websocket" {
            anyhow::bail!(
                "wecom account '{}' uses websocket mode, which is not supported by this build",
                self.account_id
            );
        }
        if message.chat_id.trim().is_empty() {
            anyhow::bail!("wecom account '{}' missing chat_id; cannot send", self.account_id);
        }
        let url = format!("{}/message/send", self.base_url.trim_end_matches('/'));
        let mut refreshed = false;
        loop {
            let token = match self.access_token().await {
                Ok(token) => token,
                Err(error) => {
                    error!(
                        "[wecom:{}] access_token error: {error:#}",
                        self.account_id
                    );
                    return Err(error);
                }
            };
            let mut body = json!({
                "touser": message.chat_id,
                "agentid": self.agent_id,
                "safe": 0,
            });
            if markdown {
                body["msgtype"] = json!("markdown");
                body["markdown"] = json!({ "content": message.text });
            } else {
                body["msgtype"] = json!("text");
                body["text"] = json!({ "content": message.text });
            }
            let client = self.client.clone();
            let attempts = self.attempts;
            let pending = with_retry(attempts, 200, || {
                let client = client.clone();
                let url = url.clone();
                let token = token.clone();
                let body = body.clone();
                async move {
                    let response = client
                        .post(&url)
                        .query(&[("access_token", token)])
                        .json(&body)
                        .send()
                        .await
                        .context("wecom message/send transport error")?;
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if !status.is_success() {
                        anyhow::bail!("wecom message/send failed: HTTP {status} {text}");
                    }
                    serde_json::from_str::<Value>(&text).context("wecom message/send invalid JSON")
                }
            })
            .await;
            let data = match pending {
                Ok(data) => data,
                Err(error) => {
                    error!(
                        "[wecom:{}] send failed chat_id={}: {error:#}",
                        self.account_id, message.chat_id
                    );
                    return Err(error);
                }
            };
            let errcode = data.get("errcode").and_then(|value| value.as_i64()).unwrap_or(0);
            if errcode == 0 {
                return Ok(());
            }
            if matches!(errcode, 40014 | 42001) && !refreshed {
                refreshed = true;
                if let Ok(mut cache) = self.access_token.lock() {
                    *cache = None;
                }
                continue;
            }
            if matches!(errcode, 40014 | 42001)
                && let Ok(mut cache) = self.access_token.lock()
            {
                *cache = None;
            }
            let error = anyhow::anyhow!("wecom send failed: {data}");
            error!(
                "[wecom:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
            return Err(error);
        }
    }
}

#[async_trait]
impl Channel for WeComChannel {
    fn channel_id(&self) -> &str {
        "wecom"
    }

    fn account_id(&self) -> &str {
        &self.account_id
    }

    fn set_message_handler(&self, handler: MessageHandler) {
        self.slot.set(handler);
    }

    fn handler(&self) -> Option<MessageHandler> {
        self.slot.get()
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.started.store(true, Ordering::SeqCst);
        info!(
            "[wecom:{}] started (connection_type={}, agent_id={}, inbound=callback endpoint)",
            self.account_id, self.connection_type, self.agent_id
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        if let Ok(mut cache) = self.access_token.lock() {
            *cache = None;
        }
        info!("[wecom:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message, false).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message, true).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        if let Some(xml) = payload.get("xml").and_then(|value| value.as_str()) {
            self.handle_message_xml(xml).await;
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        if self.connection_type == "websocket" {
            return Err(inbound_error(
                StatusCode::BAD_REQUEST,
                "wecom websocket mode does not accept webhook callbacks",
            ));
        }
        let msg_signature = request.query_param("msg_signature").unwrap_or_default();
        let timestamp = request.query_param("timestamp").unwrap_or_default();
        let nonce = request.query_param("nonce").unwrap_or_default();
        if msg_signature.is_empty() || timestamp.is_empty() || nonce.is_empty() {
            return Err(inbound_error(
                StatusCode::BAD_REQUEST,
                "missing msg_signature/timestamp/nonce",
            ));
        }
        if request.method.eq_ignore_ascii_case("GET") {
            let echo_str = request.query_param("echostr").unwrap_or_default();
            let expected = compute_signature(&self.token, &timestamp, &nonce, &echo_str);
            if !constant_time_eq(msg_signature.as_bytes(), expected.as_bytes()) {
                warn!(
                    "[wecom:{}] rejected URL verification with bad signature",
                    self.account_id
                );
                return Err(inbound_error(StatusCode::FORBIDDEN, "bad signature"));
            }
            if echo_str.is_empty() {
                return Ok(InboundReply::Text(String::new()));
            }
            let (echo, _) = self.decrypt_payload(&echo_str)?;
            return Ok(InboundReply::Text(echo));
        }
        let body = request.body_text()?;
        let encrypt = xml_field(&body, "Encrypt")
            .ok_or_else(|| inbound_error(StatusCode::BAD_REQUEST, "missing Encrypt element"))?;
        let expected = compute_signature(&self.token, &timestamp, &nonce, &encrypt);
        if !constant_time_eq(msg_signature.as_bytes(), expected.as_bytes()) {
            warn!(
                "[wecom:{}] rejected inbound callback with bad signature",
                self.account_id
            );
            return Err(inbound_error(StatusCode::FORBIDDEN, "bad signature"));
        }
        let (xml, _) = self.decrypt_payload(&encrypt)?;
        self.handle_message_xml(&xml).await;
        Ok(InboundReply::Empty)
    }
}

/// Helper for tests and admin tooling: wrap a message XML into the encrypted
/// callback body WeCom posts (`<xml><Encrypt>...</Encrypt></xml>`).
pub fn build_encrypted_callback_body(
    aes_key: &str,
    corp_id: &str,
    random16: &[u8; 16],
    message_xml: &str,
) -> anyhow::Result<String> {
    let encrypted = encrypt_wecom_message(aes_key, corp_id, random16, message_xml)?;
    let _ = xml_escape;
    Ok(format!(
        "<xml><ToUserName><![CDATA[{}]]></ToUserName><Encrypt><![CDATA[{}]]></Encrypt><AgentID><![CDATA[1]]></AgentID></xml>",
        corp_id, encrypted
    ))
}
