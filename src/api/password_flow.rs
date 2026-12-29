//! The password-reset endpoints, wired to [`crate::password_reset::OtpStore`] and the user store.
//!
//! Two things are deliberate: the request endpoint answers the same way whether or not the address
//! exists (so it cannot be used to enumerate accounts), and when no mail server is configured the
//! response says the code went to the server log instead of claiming an email was sent.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::password_reset::{OtpCheck, OtpStore};
use crate::server::{AppState, api_error, api_error_code};

fn normalise(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Sliding-window limiter for the reset endpoints. Keys combine the caller's
/// forwarded address (when present) with the target email so neither a single
/// account nor a single source can hammer the flow.
fn rate_limit_allow(bucket: &str, key: &str, limit: usize, window: Duration) -> bool {
    static LIMITER: OnceLock<Mutex<HashMap<String, Vec<Instant>>>> = OnceLock::new();
    let map = LIMITER.get_or_init(|| Mutex::new(HashMap::new()));
    let Ok(mut map) = map.lock() else {
        return false;
    };
    let now = Instant::now();
    if map.len() > 4096 {
        map.retain(|_, entries| {
            entries.retain(|at| now.duration_since(*at) < Duration::from_secs(900));
            !entries.is_empty()
        });
    }
    let entries = map.entry(format!("{bucket}:{key}")).or_default();
    entries.retain(|at| now.duration_since(*at) < window);
    if entries.len() >= limit {
        return false;
    }
    entries.push(now);
    true
}

fn client_key(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or("unknown")
        .to_string()
}

fn too_many_requests() -> Response {
    api_error(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests. Please wait and try again.",
    )
}

/// Deliver the reset code by SMTP when it is fully configured. Otherwise the
/// code stays only in the private reset store; it is never written to logs.
async fn deliver_reset_code(email: &str, code: &str) -> &'static str {
    let params = serde_json::Map::new();
    let mut config = crate::email::EmailConfig::from_params_and_env(&params);
    if config.smtp_server.trim().is_empty() {
        config.smtp_server = std::env::var("EMAIL_SMTP_HOST").unwrap_or_default();
    }
    if config.smtp_server.trim().is_empty()
        || config.email.trim().is_empty()
        || config.password.trim().is_empty()
    {
        return "server_store";
    }
    let request = crate::email::EmailRequest {
        to_email: email.to_string(),
        cc_email: String::new(),
        subject: "RayRAG password reset code".to_string(),
        content: format!(
            "<p>Your RayRAG password reset code is <b>{code}</b>.</p><p>It expires in 10 minutes. If you did not request it, ignore this message.</p>"
        ),
    };
    let sent = tokio::task::spawn_blocking(move || {
        let client = crate::email::EmailClient;
        client.send(&config, &request)
    })
    .await;
    match sent {
        Ok(Ok((true, _))) => "email",
        Ok(Ok((false, error))) => {
            tracing::error!(%email, %error, "password reset email was not accepted; code remains in the private reset store");
            "server_store"
        }
        Ok(Err(error)) => {
            tracing::error!(%email, %error, "password reset email delivery failed; code remains in the private reset store");
            "server_store"
        }
        Err(error) => {
            tracing::error!(%email, %error, "password reset email task failed; code remains in the private reset store");
            "server_store"
        }
    }
}

/// `GET`/`POST /api/v1/auth/password/forgot/captcha?email=...` — the image in front of the reset flow.
///
/// Upstream caches the answer under `captcha:{email}` for 60 seconds and refuses to send a reset code
/// until it comes back. RayRAG had the OTP half of that flow and not this half, so reset codes could be
/// requested for any address as fast as a caller liked. The answer is issued here, drawn into a real
/// PNG, and verified by [`request_otp`].
pub async fn forgot_captcha(
    Query(query): Query<CaptchaQuery>,
    headers: axum::http::HeaderMap,
) -> Response {
    let Some(email) = query
        .email
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return api_error(StatusCode::BAD_REQUEST, "An email address is required.");
    };
    if !rate_limit_allow(
        "captcha",
        &format!("{}:{email}", client_key(&headers)),
        20,
        Duration::from_secs(600),
    ) {
        return too_many_requests();
    }
    let code = crate::captcha::CaptchaStore::shared().issue(email);
    let png = match crate::captcha::render_png(&code) {
        Ok(png) => png,
        Err(error) => {
            // The answer must not be reported as issued when the image could not be drawn, or the
            // caller would be asked for something they were never shown.
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the captcha image could not be rendered: {error}"),
            );
        }
    };
    (
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (
                axum::http::header::HeaderName::from_static("x-captcha-ttl"),
                "60",
            ),
        ],
        png,
    )
        .into_response()
}

#[derive(Debug, serde::Deserialize, Default)]
pub struct CaptchaQuery {
    #[serde(default)]
    pub email: Option<String>,
}

/// `POST /api/v1/auth/password/forgot/otp`.
pub async fn request_otp(headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    let Some(email) = normalise(&body, "email") else {
        return api_error(StatusCode::BAD_REQUEST, "An email address is required.");
    };
    if !rate_limit_allow(
        "otp_request",
        &format!("{}:{email}", client_key(&headers)),
        5,
        Duration::from_secs(900),
    ) {
        return too_many_requests();
    }
    // The captcha comes first, as upstream orders it: without it a caller can ask for reset codes for
    // arbitrary addresses in a loop. The message distinguishes "asked for nothing" from "answered
    // wrongly or too late", because those need different things from the user.
    let Some(answer) = normalise(&body, "captcha") else {
        return api_error_code(
            StatusCode::BAD_REQUEST,
            crate::server::code::INVALID_OR_MISSING_DATA,
            "A captcha answer is required; fetch the image from /api/v1/auth/password/forgot/captcha first.",
        );
    };
    if !crate::captcha::CaptchaStore::shared().verify(&email, &answer) {
        return api_error_code(
            StatusCode::BAD_REQUEST,
            crate::server::code::INVALID_OR_MISSING_DATA,
            "The captcha answer is wrong, or the image has expired. Fetch a new image and try again.",
        );
    }
    let store = OtpStore::shared();
    let code = match store.issue(&email) {
        Ok(code) => code,
        Err(error) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the reset code could not be stored: {error}"),
            );
        }
    };
    let delivered_by = deliver_reset_code(&email, &code).await;
    if delivered_by == "email" {
        tracing::info!(%email, "password reset code delivered by email");
    } else {
        tracing::warn!(
            %email,
            "password reset code issued; no mail transport is configured, so it is only in the private reset store"
        );
    }
    Json(json!({
        "code": 0,
        "data": {
            "email": email,
            "delivered_by": delivered_by,
            "expires_in_seconds": 600
        },
        "message": if delivered_by == "email" {
            "A reset code has been sent.".to_string()
        } else {
            "No mail transport is configured. Ask the server administrator to read the reset code from the RayRAG data directory (password_reset.json, mode 0600).".to_string()
        }
    }))
    .into_response()
}

/// `POST /api/v1/auth/password/forgot/otp/verify`.
pub async fn verify_otp(headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    let (Some(email), Some(code)) = (normalise(&body, "email"), normalise(&body, "code")) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "An email address and a code are required.",
        );
    };
    if !rate_limit_allow(
        "otp_verify",
        &format!("{}:{email}", client_key(&headers)),
        15,
        Duration::from_secs(900),
    ) {
        return too_many_requests();
    }
    match OtpStore::shared().verify(&email, &code) {
        Ok(OtpCheck::Ok) => Json(json!({
            "code": 0,
            "data": { "verified": true },
            "message": "Code accepted. You can now set a new password."
        }))
        .into_response(),
        Ok(OtpCheck::Missing) => api_error(
            StatusCode::BAD_REQUEST,
            "No reset code has been requested for this address, or it was already used.",
        ),
        Ok(OtpCheck::Expired) => api_error(
            StatusCode::BAD_REQUEST,
            "This reset code has expired. Request a new one.",
        ),
        Ok(OtpCheck::TooManyAttempts) => api_error(
            StatusCode::BAD_REQUEST,
            "Too many wrong attempts for this code. Request a new one.",
        ),
        Ok(OtpCheck::WrongCode { remaining }) => api_error(
            StatusCode::BAD_REQUEST,
            &format!("That code is not correct. {remaining} attempt(s) left."),
        ),
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("the reset code could not be checked: {error}"),
        ),
    }
}

/// `POST /api/v1/auth/password/reset`.
pub async fn reset_password(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let (Some(email), Some(code), Some(password)) = (
        normalise(&body, "email"),
        normalise(&body, "code"),
        normalise(&body, "password"),
    ) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "An email address, a code and a new password are required.",
        );
    };
    if !rate_limit_allow(
        "password_reset",
        &format!("{}:{email}", client_key(&headers)),
        10,
        Duration::from_secs(900),
    ) {
        return too_many_requests();
    }
    let otp = OtpStore::shared();
    // A reset requires a code that was verified; verifying again here keeps the two-step flow
    // usable by API clients that skip the verify call.
    match otp.verify(&email, &code) {
        Ok(OtpCheck::Ok) => {}
        Ok(OtpCheck::Missing) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "No reset code has been requested for this address, or it was already used.",
            );
        }
        Ok(OtpCheck::Expired) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "This reset code has expired. Request a new one.",
            );
        }
        Ok(OtpCheck::TooManyAttempts) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "Too many wrong attempts for this code. Request a new one.",
            );
        }
        Ok(OtpCheck::WrongCode { remaining }) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!("That code is not correct. {remaining} attempt(s) left."),
            );
        }
        Err(error) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the reset code could not be checked: {error}"),
            );
        }
    }
    let Some(user) = state.users.get_user(&email) else {
        return api_error(StatusCode::BAD_REQUEST, "No account uses that address.");
    };
    match crate::server::update_account_password(&state, &user.id, None, &password).await {
        Ok(true) => {
            state.users.logout_user_tokens(&user.id);
            if let Err(error) = state.api_tokens.delete_for_tenant(&user.id) {
                tracing::error!(%error, user_id = %user.id, "Failed to revoke API keys after password reset");
            }
        }
        Ok(false) => return api_error(StatusCode::BAD_REQUEST, "No account uses that address."),
        Err(error) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!("the password update failed: {error}"),
            );
        }
    }
    match otp.consume_verified(&email) {
        Ok(true) => {}
        Ok(false) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "The reset code could not be consumed; request a new one.",
            );
        }
        Err(error) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the reset code could not be consumed: {error}"),
            );
        }
    }
    Json(json!({
        "code": 0,
        "data": { "email": email },
        "message": "Password updated. Sign in with the new password."
    }))
    .into_response()
}
