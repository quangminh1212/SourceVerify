//! `POST /api/auth`: exchange a Google ID token for a SourceVerify API key.

use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};

use crate::{
    error::{json_response, ApiError},
    http::{client_ip, cors_headers, enforce_rate_limit, peer_addr, preflight, rate_limit_headers},
    AppState, SMALL_BODY_LIMIT,
};

const MAX_CREDENTIAL_LEN: usize = 4096;

pub async fn options(State(st): State<AppState>, headers: HeaderMap) -> Response {
    preflight(&headers, &st.config)
}

pub async fn post(State(st): State<AppState>, req: Request) -> Response {
    let cors = cors_headers(req.headers(), &st.config);
    let ip = client_ip(req.headers(), peer_addr(&req), st.config.trust_proxy);
    let mut resp = match handle(&st, req.into_body(), &cors, &ip).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    };
    resp.headers_mut().extend(cors);
    resp
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty())
}

async fn handle(st: &AppState, body: Body, cors: &HeaderMap, ip: &str) -> Result<Response, ApiError> {
    enforce_rate_limit(&st.auth_limiter, ip, cors)?;

    let raw = to_bytes(body, SMALL_BODY_LIMIT)
        .await
        .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"))?;
    let parsed: Value = serde_json::from_slice(&raw).map_err(|_| ApiError::bad_request("Invalid JSON body"))?;
    let credential = match parsed.get("credential") {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) if c.is_empty() => None,
        Some(Value::String(c)) => Some(c.as_str()),
        Some(_) => return Err(ApiError::bad_request("Invalid Google credential token")),
    };
    let Some(credential) = credential else {
        return Err(ApiError::bad_request("Missing Google credential token"));
    };
    if credential.len() > MAX_CREDENTIAL_LEN {
        return Err(ApiError::bad_request("Invalid Google credential token"));
    }

    // Verify with Google. The token goes in the query string via proper encoding.
    let verify = st
        .google_client
        .get(&st.config.google_tokeninfo_url)
        .query(&[("id_token", credential)])
        .send()
        .await
        .map_err(|e| {
            tracing::warn!("tokeninfo request failed: {}", e.without_url());
            ApiError::new(StatusCode::BAD_GATEWAY, "Authentication service unavailable")
        })?;
    if !verify.status().is_success() {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Invalid Google token"));
    }
    let info_bytes = verify
        .bytes()
        .await
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "Authentication service unavailable"))?;
    if info_bytes.len() > 64 * 1024 {
        return Err(ApiError::new(StatusCode::BAD_GATEWAY, "Authentication service unavailable"));
    }
    let info: Value = serde_json::from_slice(&info_bytes)
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "Authentication service unavailable"))?;

    // The Next.js route accepted any Google token. When a client id is configured we
    // additionally require the token was issued for *this* app, and a verified email.
    if let Some(expected) = &st.config.google_client_id {
        if s(&info, "aud") != Some(expected.as_str()) {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Invalid Google token"));
        }
    }
    if info.get("email_verified").is_some_and(|v| v == "false" || v == &Value::Bool(false)) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Invalid Google token"));
    }

    let (Some(google_id), Some(email)) = (s(&info, "sub"), s(&info, "email")) else {
        return Err(ApiError::bad_request("Could not extract user info from Google token"));
    };
    let name = s(&info, "name").unwrap_or(email);
    let picture = s(&info, "picture").unwrap_or("");

    let (entry, created) = st
        .keys
        .create_or_get(google_id, email, name, picture)
        .ok_or_else(ApiError::internal)?;
    if created {
        st.keys.save().await;
    }

    let mut resp = json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "data": {
                "apiKey": entry.api_key,
                "email": entry.email,
                "name": entry.name,
                "picture": entry.picture,
                "createdAt": entry.created_at,
                "usageCount": entry.usage_count,
            }
        }),
    );
    for (k, v) in rate_limit_headers(&st.auth_limiter, ip) {
        if let Ok(v) = v.parse() {
            resp.headers_mut().insert(k, v);
        }
    }
    Ok(resp)
}
