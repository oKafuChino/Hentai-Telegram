use crate::{json_err, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use ht_core::security::unix_now;
use ht_db::NodeRow;
use serde_json::Value;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use sha2::Digest;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

const MAX_INIT_DATA_LENGTH: usize = 16384;
const CLOCK_SKEW_SECONDS: f64 = 120.0;

#[derive(Debug, Clone)]
pub struct TgSession {
    pub user_id: i64,
    pub user: Value,
    pub auth_date: i64,
    pub query_id: String,
}

#[derive(Debug, Clone)]
pub struct InitDataError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

pub fn validate_init_data(
    raw_init_data: &str,
    bot_token: &str,
    allowed_user_ids: &BTreeSet<i64>,
    max_age: i64,
    now_override: Option<f64>,
) -> Result<TgSession, InitDataError> {
    let raw = raw_init_data.trim();
    if raw.is_empty() {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "缺少 Telegram Mini App 身份凭据".to_string(),
        });
    }
    if raw.len() > MAX_INIT_DATA_LENGTH {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "身份凭据长度超出限制".to_string(),
        });
    }
    if bot_token.is_empty() {
        return Err(InitDataError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "SERVER_CONFIG",
            message: "服务端未配置 Bot Token".to_string(),
        });
    }

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        let key = k.into_owned();
        if fields.contains_key(&key) {
            return Err(InitDataError {
                status: StatusCode::UNAUTHORIZED,
                code: "UNAUTHORIZED",
                message: "initData 包含重复字段".to_string(),
            });
        }
        fields.insert(key, v.into_owned());
    }

    let received_hash = fields.get("hash").cloned().unwrap_or_default();
    if received_hash.len() != 64 || !received_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "initData 签名格式无效".to_string(),
        });
    }

    let dcs = fields
        .iter()
        .filter(|(k, _)| k.as_str() != "hash")
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut sk_mac = HmacSha256::new_from_slice(b"WebAppData").unwrap();
    sk_mac.update(bot_token.as_bytes());
    let secret_key = sk_mac.finalize().into_bytes();

    let mut data_mac = HmacSha256::new_from_slice(&secret_key).unwrap();
    data_mac.update(dcs.as_bytes());
    let expected_hex = hex::encode(data_mac.finalize().into_bytes());

    let recv_lower = received_hash.to_ascii_lowercase();
    if !bool::from(expected_hex.as_bytes().ct_eq(recv_lower.as_bytes())) {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "initData 签名校验失败".to_string(),
        });
    }

    let auth_date = fields
        .get("auth_date")
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "initData 缺少有效的 auth_date".to_string(),
        })?;
    let now = now_override.unwrap_or_else(unix_now);
    if auth_date as f64 > now + CLOCK_SKEW_SECONDS {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "initData 签发时间无效".to_string(),
        });
    }
    if now - (auth_date as f64) > max_age as f64 {
        return Err(InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "SESSION_EXPIRED",
            message: "登录状态已过期，请重新打开 Mini App".to_string(),
        });
    }

    let raw_user = fields.get("user").ok_or_else(|| InitDataError {
        status: StatusCode::UNAUTHORIZED,
        code: "UNAUTHORIZED",
        message: "initData 缺少用户信息".to_string(),
    })?;
    let user_obj: Value = serde_json::from_str(raw_user).map_err(|_| InitDataError {
        status: StatusCode::UNAUTHORIZED,
        code: "UNAUTHORIZED",
        message: "initData 用户信息解析失败".to_string(),
    })?;
    let uid = user_obj
        .get("id")
        .and_then(|v| v.as_i64())
        .filter(|&id| id > 0)
        .ok_or_else(|| InitDataError {
            status: StatusCode::UNAUTHORIZED,
            code: "UNAUTHORIZED",
            message: "initData 用户 ID 无效".to_string(),
        })?;
    if user_obj
        .get("is_bot")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(InitDataError {
            status: StatusCode::FORBIDDEN,
            code: "FORBIDDEN",
            message: "机器人账号不可访问管理面板".to_string(),
        });
    }
    if !allowed_user_ids.contains(&uid) {
        return Err(InitDataError {
            status: StatusCode::FORBIDDEN,
            code: "FORBIDDEN",
            message: "仅限管理员使用该管理面板".to_string(),
        });
    }

    Ok(TgSession {
        user_id: uid,
        user: user_obj,
        auth_date,
        query_id: fields.get("query_id").cloned().unwrap_or_default(),
    })
}

pub async fn miniapp_auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    let raw = req
        .headers()
        .get("x-telegram-init-data")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            req.headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| {
                    let s = s.trim();
                    if s.len() > 4 && s[..4].eq_ignore_ascii_case("tma ") {
                        Some(s[4..].trim().to_string())
                    } else {
                        None
                    }
                })
        })
        .unwrap_or_default();

    match validate_init_data(
        &raw,
        &state.settings.telegram_bot_token,
        &state.settings.allowed_user_ids,
        state.settings.miniapp_init_data_ttl,
        None,
    ) {
        Ok(session) => {
            req.extensions_mut().insert(session);
            next.run(req).await
        }
        Err(err) => json_err(err.message, err.status, err.code),
    }
}

pub async fn worker_auth_middleware(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if !state.settings.worker_api_enabled {
        return json_err(
            "多节点 Worker API 未启用",
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
        );
    }
    let token = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let s = s.trim();
            if s.len() > 7 && s[..7].eq_ignore_ascii_case("bearer ") {
                Some(s[7..].trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    if token.is_empty() {
        return json_err(
            "缺少 Worker Bearer Token",
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
        );
    }
    let token_hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    static NEG_CACHE: OnceLock<Mutex<HashMap<[u8; 32], f64>>> = OnceLock::new();
    let cache = NEG_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let now = unix_now();
    if cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token_hash)
        .is_some_and(|exp| *exp > now)
    {
        return json_err(
            "Worker Token 无效",
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
        );
    }
    let db = state.db.clone();
    let token_check = token.clone();
    let node: Option<NodeRow> =
        match tokio::task::spawn_blocking(move || db.authenticate_worker_token(&token_check)).await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                return json_err(e.to_string(), StatusCode::INTERNAL_SERVER_ERROR, "DB_ERROR")
            }
            Err(e) => {
                return json_err(
                    format!("鉴权线程异常: {e}"),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                )
            }
        };
    let Some(node) = node else {
        let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 4096 {
            map.retain(|_, exp| *exp > now);
            if map.len() >= 4096 {
                map.clear();
            }
        }
        map.insert(token_hash, now + 5.0);
        return json_err(
            "Worker Token 无效",
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
        );
    };
    if !node.enabled {
        return json_err(
            "该节点已被管理员禁用",
            StatusCode::FORBIDDEN,
            "NODE_DISABLED",
        );
    }
    req.extensions_mut().insert(node);
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Vector {
        name: String,
        init_data: String,
        bot_token: String,
        allowed_user_ids: Vec<i64>,
        max_age: i64,
        now: f64,
        expect_ok: bool,
        expect_user_id: Option<i64>,
        expect_code: Option<String>,
    }

    #[test]
    fn golden_init_data_vectors() {
        let raw = include_str!("../../../tests/fixtures/golden/init_data_vectors.json");
        let vectors: Vec<Vector> = serde_json::from_str(raw).unwrap();
        for v in vectors {
            let allowed: BTreeSet<i64> = v.allowed_user_ids.into_iter().collect();
            let res =
                validate_init_data(&v.init_data, &v.bot_token, &allowed, v.max_age, Some(v.now));
            assert_eq!(res.is_ok(), v.expect_ok, "vector={}", v.name);
            if let Ok(sess) = res {
                assert_eq!(Some(sess.user_id), v.expect_user_id, "vector={}", v.name);
            } else if let Err(e) = res {
                assert_eq!(Some(e.code.to_string()), v.expect_code, "vector={}", v.name);
            }
        }
    }
}
