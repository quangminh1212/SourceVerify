//! `POST /api/analyze`: image analysis for API-key holders (multipart, JSON base64, or raw bytes).

use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    extract::{FromRequest, Multipart, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{
    alphabet,
    engine::{general_purpose::GeneralPurposeConfig, DecodePaddingMode, GeneralPurpose},
    Engine,
};
use serde_json::{json, Value};

use crate::{
    analyzer::{self, AnalyzeError},
    error::{json_response, ApiError},
    http::{client_ip, cors_headers, enforce_rate_limit, peer_addr, preflight, rate_limit_headers},
    util::iso_now,
    AppState, ANALYZE_BODY_LIMIT, MAX_IMAGE_BYTES,
};

pub async fn options(State(st): State<AppState>, headers: HeaderMap) -> Response {
    preflight(&headers, &st.config)
}

pub async fn post(State(st): State<AppState>, req: Request) -> Response {
    let cors = cors_headers(req.headers(), &st.config);
    let ip = client_ip(req.headers(), peer_addr(&req), st.config.trust_proxy);
    let mut resp = match handle(&st, req, &cors, &ip).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    };
    resp.headers_mut().extend(cors);
    resp
}

fn api_key(h: &HeaderMap) -> Option<String> {
    let direct = h.get("x-api-key").and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty());
    if let Some(k) = direct {
        return Some(k.to_owned());
    }
    let auth = h.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if auth.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let key = match auth.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("bearer ") => auth[7..].trim(),
        _ => auth,
    };
    (!key.is_empty()).then(|| key.to_owned())
}

async fn handle(st: &AppState, req: Request, cors: &HeaderMap, ip: &str) -> Result<Response, ApiError> {
    enforce_rate_limit(&st.analyze_limiter, ip, cors)?;

    let key = api_key(req.headers()).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "Missing API key. Include X-API-Key header or Authorization: Bearer <key>",
        )
    })?;
    let uses = st
        .keys
        .validate(&key)
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Invalid API key"))?;
    if uses % crate::keystore::SAVE_EVERY == 0 {
        let keys = st.keys.clone();
        tokio::spawn(async move { keys.save().await });
    }

    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_length = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());

    let (bytes, file_name) = if content_type.contains("multipart/form-data") {
        read_multipart(req).await?
    } else if content_type.contains("application/json") {
        read_json(req.into_body()).await?
    } else {
        if content_length.is_some_and(|n| n > MAX_IMAGE_BYTES) {
            return Err(too_large());
        }
        let b = read_body(req.into_body()).await?;
        if b.is_empty() {
            return Err(ApiError::bad_request("Empty request body"));
        }
        (b, "uploaded.jpg".to_owned())
    };

    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(too_large());
    }
    if bytes.is_empty() {
        return Err(ApiError::bad_request("Empty image"));
    }

    // Bound concurrent CPU/memory-heavy work; queue briefly, then shed load.
    let permit = tokio::time::timeout(Duration::from_secs(10), st.analyze_slots.acquire())
        .await
        .map_err(|_| busy())?
        .map_err(|_| busy())?;
    let max_decode = st.config.max_decode_bytes;
    let joined = tokio::task::spawn_blocking(move || analyzer::analyze_image_bytes(&bytes, &file_name, max_decode)).await;
    drop(permit);

    let result = match joined {
        Ok(Ok(r)) => r,
        Ok(Err(AnalyzeError::TooLarge(m))) => return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, m)),
        Ok(Err(AnalyzeError::Unsupported(m))) => {
            return Err(ApiError::with_body(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": "Could not decode image", "message": m }),
            ))
        }
        Err(e) => {
            tracing::error!("analysis task failed: {e}");
            return Err(ApiError::with_body(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Analysis failed", "message": "Internal processing error" }),
            ));
        }
    };

    let mut resp = json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "data": result,
            "meta": { "apiVersion": "v1", "timestamp": iso_now() },
        }),
    );
    for (k, v) in rate_limit_headers(&st.analyze_limiter, ip) {
        if let Ok(v) = v.parse() {
            resp.headers_mut().insert(k, v);
        }
    }
    Ok(resp)
}

fn too_large() -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Image too large. Maximum 10MB.")
}

fn busy() -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Server busy, retry shortly").header(header::RETRY_AFTER, "5")
}

async fn read_body(body: Body) -> Result<Vec<u8>, ApiError> {
    match to_bytes(body, ANALYZE_BODY_LIMIT).await {
        Ok(b) => Ok(b.to_vec()),
        Err(e) => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("length limit") {
                Err(too_large())
            } else {
                Err(ApiError::bad_request("Could not read request body"))
            }
        }
    }
}

async fn read_multipart(req: Request) -> Result<(Vec<u8>, String), ApiError> {
    let mut mp = Multipart::from_request(req, &())
        .await
        .map_err(|e| ApiError::new(e.status(), "Invalid multipart request"))?;
    loop {
        let field = mp
            .next_field()
            .await
            .map_err(|e| ApiError::new(e.status(), "Invalid multipart body"))?;
        let Some(field) = field else {
            return Err(ApiError::bad_request("No 'image' field in form data"));
        };
        if field.name() != Some("image") {
            continue;
        }
        let name = field
            .file_name()
            .filter(|n| !n.is_empty())
            .map(|n| n.chars().take(255).collect::<String>())
            .unwrap_or_else(|| "uploaded.jpg".to_owned());
        let data = field
            .bytes()
            .await
            .map_err(|e| ApiError::new(e.status(), "Invalid multipart body"))?;
        return Ok((data.to_vec(), name));
    }
}

async fn read_json(body: Body) -> Result<(Vec<u8>, String), ApiError> {
    let raw = read_body(body).await?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| ApiError::bad_request("Invalid JSON body"))?;
    let image = match v.get("image") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(ApiError::bad_request("'image' must be a base64 encoded string")),
    };
    let Some(image) = image else {
        return Err(ApiError::bad_request("Missing 'image' field (base64 encoded)"));
    };
    let file_name = v
        .get("fileName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(255).collect::<String>())
        .unwrap_or_else(|| "uploaded.jpg".to_owned());
    let bytes = decode_base64_lenient(strip_data_uri(image));
    Ok((bytes, file_name))
}

/// Strip a leading `data:image/<word>;base64,` prefix.
pub fn strip_data_uri(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("data:image/") else { return s };
    let sub_len = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
    if sub_len == 0 {
        return s;
    }
    rest[sub_len..].strip_prefix(";base64,").unwrap_or(s)
}

/// Node's `Buffer.from(s, "base64")` semantics: ignores invalid characters, accepts the
/// URL-safe alphabet and missing padding.
pub fn decode_base64_lenient(s: &str) -> Vec<u8> {
    let mut clean: Vec<u8> = s
        .bytes()
        .take_while(|b| *b != b'=') // padding terminates the data, like Node
        .filter_map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => Some(b),
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    ENGINE.decode(&clean).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_uri_prefix() {
        assert_eq!(strip_data_uri("data:image/png;base64,AAAA"), "AAAA");
        assert_eq!(strip_data_uri("data:image/svg;base64,AAAA"), "AAAA");
        assert_eq!(strip_data_uri("data:text/plain;base64,AAAA"), "data:text/plain;base64,AAAA");
        assert_eq!(strip_data_uri("data:image/;base64,AAAA"), "data:image/;base64,AAAA");
        assert_eq!(strip_data_uri("AAAA"), "AAAA");
    }

    #[test]
    fn lenient_base64_matches_node() {
        assert_eq!(decode_base64_lenient("aGVsbG8="), b"hello");
        assert_eq!(decode_base64_lenient("aGVsbG8"), b"hello");
        assert_eq!(decode_base64_lenient("aGVs bG8=\n"), b"hello");
        assert_eq!(decode_base64_lenient("-_-_"), decode_base64_lenient("+/+/"));
        assert!(decode_base64_lenient("!!!!").is_empty());
        assert!(decode_base64_lenient("").is_empty());
        assert_eq!(decode_base64_lenient("aGVsbG8=x"), b"hello"); // stray trailing char dropped
    }

    #[test]
    fn api_key_extraction() {
        let mut h = HeaderMap::new();
        assert_eq!(api_key(&h), None);
        h.insert("authorization", "Bearer sv_abc".parse().unwrap());
        assert_eq!(api_key(&h).as_deref(), Some("sv_abc"));
        h.insert("x-api-key", "sv_direct".parse().unwrap());
        assert_eq!(api_key(&h).as_deref(), Some("sv_direct"));
        let mut h = HeaderMap::new();
        h.insert("authorization", "bearer ".parse().unwrap());
        assert_eq!(api_key(&h), None);
        h.insert("authorization", "sv_raw".parse().unwrap());
        assert_eq!(api_key(&h).as_deref(), Some("sv_raw"));
    }
}
