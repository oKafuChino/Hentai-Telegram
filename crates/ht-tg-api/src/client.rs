use reqwest::multipart::{Form, Part};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

const MAX_TG_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TG_UPLOAD_RESPONSE_BYTES: usize = 256 * 1024;

async fn read_bytes_bounded(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(format!("response body exceeds limit ({max_bytes} bytes)"));
        }
    }
    let mut out = Vec::new();
    while let Some(b) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        if out.len().saturating_add(b.len()) > max_bytes {
            return Err(format!("response body exceeds limit ({max_bytes} bytes)"));
        }
        out.extend_from_slice(&b);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct TgError {
    pub code: i64,
    pub description: String,
    pub retry_after: Option<u64>,
}

impl TgError {
    pub fn is_not_modified(&self) -> bool {
        self.description
            .to_ascii_lowercase()
            .contains("message is not modified")
    }

    pub fn is_not_found(&self) -> bool {
        let low = self.description.to_ascii_lowercase();
        low.contains("message to delete not found")
            || low.contains("message not found")
            || low.contains("message to edit not found")
    }

    pub fn is_cant_delete_or_rights(&self) -> bool {
        let low = self.description.to_ascii_lowercase();
        low.contains("message can't be deleted") || low.contains("not enough rights")
    }

    pub fn is_cant_edit(&self) -> bool {
        let low = self.description.to_ascii_lowercase();
        low.contains("message can't be edited")
            || low.contains("chat not found")
            || low.contains("message is too long")
            || low.contains("can't parse entities")
    }
}

impl fmt::Display for TgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Telegram API error ({}): {}",
            self.code, self.description
        )
    }
}

impl std::error::Error for TgError {}

#[derive(Debug, Clone, Deserialize)]
pub struct TgUser {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatInfo {
    pub id: i64,
    #[serde(rename = "type")]
    pub chat_type: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatMemberInfo {
    pub status: String,
    #[serde(default)]
    pub can_post_messages: Option<bool>,
    #[serde(default)]
    pub can_delete_messages: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SentMessage {
    pub message_id: i64,
    pub chat: ChatInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TgMessage {
    pub message_id: i64,
    pub chat: ChatInfo,
    #[serde(default)]
    pub from: Option<TgUser>,
    #[serde(default)]
    pub sender_chat: Option<ChatInfo>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TgCallbackQuery {
    pub id: String,
    pub from: TgUser,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TgUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TgMessage>,
    #[serde(default)]
    pub callback_query: Option<TgCallbackQuery>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebAppInfo {
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InlineKeyboardButton {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_app: Option<WebAppInfo>,
}

impl InlineKeyboardButton {
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: Some(data.into()),
            web_app: None,
        }
    }

    pub fn web_app(text: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            callback_data: None,
            web_app: Some(WebAppInfo { url: url.into() }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InlineKeyboardMarkup {
    pub inline_keyboard: Vec<Vec<InlineKeyboardButton>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LinkPreviewOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefer_large_media: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_above_text: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BotCommandDef {
    pub command: String,
    pub description: String,
}

#[derive(Clone)]
pub struct TgClient {
    http: Client,
    base_url: String,
    token: String,
}

impl TgClient {
    pub fn new(token: &str) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| Client::new());
        let trimmed = token.trim().to_string();
        Self {
            http,
            base_url: format!("https://api.telegram.org/bot{trimmed}"),
            token: trimmed,
        }
    }

    fn redact(&self, s: &str) -> String {
        let out = s.replace(&self.base_url, "[TELEGRAM_API]");
        if self.token.len() >= 8 {
            out.replace(&self.token, "[REDACTED]")
        } else {
            out
        }
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        body: &Value,
        timeout_secs: u64,
    ) -> Result<T, TgError> {
        let resp = self
            .http
            .post(format!("{}/{method}", self.base_url))
            .json(body)
            .timeout(Duration::from_secs(timeout_secs))
            .send()
            .await
            .map_err(|e| TgError {
                code: -1,
                description: self.redact(&e.without_url().to_string()),
                retry_after: None,
            })?;
        let http_status = resp.status();
        let raw = read_bytes_bounded(resp, MAX_TG_RESPONSE_BYTES)
            .await
            .map_err(|e| TgError {
                code: http_status.as_u16() as i64,
                description: self.redact(&e),
                retry_after: None,
            })?;
        let env: Value = serde_json::from_slice(&raw).map_err(|e| TgError {
            code: http_status.as_u16() as i64,
            description: format!(
                "invalid json response (HTTP {}): {}",
                http_status.as_u16(),
                self.redact(&e.to_string())
            ),
            retry_after: None,
        })?;
        if !env.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            let code = env
                .get("error_code")
                .and_then(|v| v.as_i64())
                .unwrap_or(http_status.as_u16() as i64);
            let desc = self.redact(
                env.get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown error"),
            );
            let retry_after = env
                .get("parameters")
                .and_then(|p| p.get("retry_after"))
                .and_then(|v| v.as_u64());
            return Err(TgError {
                code,
                description: desc,
                retry_after,
            });
        }
        let result = env.get("result").cloned().unwrap_or(Value::Null);
        serde_json::from_value(result).map_err(|e| TgError {
            code: -1,
            description: format!("failed to decode result: {}", self.redact(&e.to_string())),
            retry_after: None,
        })
    }

    pub async fn get_me(&self) -> Result<TgUser, TgError> {
        self.call("getMe", &json!({}), 20).await
    }

    pub async fn get_updates(&self, offset: i64, timeout: u64) -> Result<Vec<TgUpdate>, TgError> {
        self.call(
            "getUpdates",
            &json!({
                "offset": offset,
                "timeout": timeout,
                "allowed_updates": ["message", "callback_query"],
            }),
            timeout + 15,
        )
        .await
    }

    pub async fn send_message(
        &self,
        chat_id: &Value,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<&InlineKeyboardMarkup>,
        link_preview_options: Option<&LinkPreviewOptions>,
        disable_notification: bool,
    ) -> Result<SentMessage, TgError> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
        });
        if let Some(pm) = parse_mode {
            body["parse_mode"] = json!(pm);
        }
        if let Some(rm) = reply_markup {
            body["reply_markup"] = serde_json::to_value(rm).unwrap_or(Value::Null);
        }
        if let Some(lp) = link_preview_options {
            body["link_preview_options"] = serde_json::to_value(lp).unwrap_or(Value::Null);
        }
        if disable_notification {
            body["disable_notification"] = json!(true);
        }
        self.call("sendMessage", &body, 30).await
    }

    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
        parse_mode: Option<&str>,
        reply_markup: Option<&InlineKeyboardMarkup>,
    ) -> Result<(), TgError> {
        let mut body = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
        });
        if let Some(pm) = parse_mode {
            body["parse_mode"] = json!(pm);
        }
        if let Some(rm) = reply_markup {
            body["reply_markup"] = serde_json::to_value(rm).unwrap_or(Value::Null);
        }
        let _: Value = self.call("editMessageText", &body, 30).await?;
        Ok(())
    }

    pub async fn delete_message(&self, chat_id: &Value, message_id: i64) -> Result<(), TgError> {
        let _: bool = self
            .call(
                "deleteMessage",
                &json!({ "chat_id": chat_id, "message_id": message_id }),
                20,
            )
            .await?;
        Ok(())
    }

    pub async fn send_document(
        &self,
        chat_id: i64,
        filename: &str,
        bytes: Vec<u8>,
        caption: &str,
        parse_mode: Option<&str>,
    ) -> Result<SentMessage, TgError> {
        let part = Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
            .map_err(|e| TgError {
                code: -1,
                description: e.to_string().replace(&self.base_url, "[TELEGRAM_API]"),
                retry_after: None,
            })?;
        let mut form = Form::new()
            .text("chat_id", chat_id.to_string())
            .text("caption", caption.to_string())
            .part("document", part);
        if let Some(pm) = parse_mode {
            form = form.text("parse_mode", pm.to_string());
        }
        let resp = self
            .http
            .post(format!("{}/sendDocument", self.base_url))
            .multipart(form)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| TgError {
                code: -1,
                description: self.redact(&e.without_url().to_string()),
                retry_after: None,
            })?;
        let http_status = resp.status();
        let raw = read_bytes_bounded(resp, MAX_TG_UPLOAD_RESPONSE_BYTES)
            .await
            .map_err(|e| TgError {
                code: http_status.as_u16() as i64,
                description: self.redact(&e),
                retry_after: None,
            })?;
        let env: Value = serde_json::from_slice(&raw).map_err(|e| TgError {
            code: http_status.as_u16() as i64,
            description: format!(
                "invalid json response (HTTP {}): {}",
                http_status.as_u16(),
                self.redact(&e.to_string())
            ),
            retry_after: None,
        })?;
        if !env.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err(TgError {
                code: env
                    .get("error_code")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(http_status.as_u16() as i64),
                description: self.redact(
                    env.get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("sendDocument failed"),
                ),
                retry_after: env
                    .get("parameters")
                    .and_then(|p| p.get("retry_after"))
                    .and_then(|v| v.as_u64()),
            });
        }
        serde_json::from_value(env["result"].clone()).map_err(|e| TgError {
            code: -1,
            description: self.redact(&e.to_string()),
            retry_after: None,
        })
    }

    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<(), TgError> {
        let truncated: String = text.chars().take(200).collect();
        let _: bool = self
            .call(
                "answerCallbackQuery",
                &json!({
                    "callback_query_id": callback_query_id,
                    "text": truncated,
                    "show_alert": show_alert,
                }),
                15,
            )
            .await?;
        Ok(())
    }

    pub async fn get_chat(&self, chat_id: &Value) -> Result<ChatInfo, TgError> {
        self.call("getChat", &json!({ "chat_id": chat_id }), 20)
            .await
    }

    pub async fn get_chat_member(
        &self,
        chat_id: i64,
        user_id: i64,
    ) -> Result<ChatMemberInfo, TgError> {
        self.call(
            "getChatMember",
            &json!({ "chat_id": chat_id, "user_id": user_id }),
            20,
        )
        .await
    }

    pub async fn delete_my_commands(&self, scope_type: &str) -> Result<(), TgError> {
        let _: bool = self
            .call(
                "deleteMyCommands",
                &json!({ "scope": { "type": scope_type } }),
                20,
            )
            .await?;
        Ok(())
    }

    pub async fn set_my_commands(
        &self,
        commands: &[BotCommandDef],
        scope_type: &str,
    ) -> Result<(), TgError> {
        let _: bool = self
            .call(
                "setMyCommands",
                &json!({
                    "commands": commands,
                    "scope": { "type": scope_type },
                }),
                20,
            )
            .await?;
        Ok(())
    }

    pub async fn set_chat_menu_button(
        &self,
        chat_id: i64,
        web_app: Option<(&str, &str)>,
    ) -> Result<(), TgError> {
        let menu_button = match web_app {
            Some((text, url)) => json!({
                "type": "web_app",
                "text": text,
                "web_app": { "url": url },
            }),
            None => json!({ "type": "default" }),
        };
        let _: bool = self
            .call(
                "setChatMenuButton",
                &json!({ "chat_id": chat_id, "menu_button": menu_button }),
                20,
            )
            .await?;
        Ok(())
    }
}
