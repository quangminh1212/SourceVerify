//! `POST /api/extract-url`: pull the first image (and metadata) out of a social-media page.

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use reqwest::Url;
use serde_json::{json, Value};

use crate::{
    error::{json_response, ApiError},
    extract::{check_url, extract_media_from_html, is_allowed_domain, sanitize_name},
    http::{client_ip, enforce_rate_limit, peer_addr},
    AppState, SMALL_BODY_LIMIT,
};

/// Only the first 200 KB of the page are parsed.
const MAX_HTML_BYTES: usize = 200_000;
/// Largest image we are willing to download and base64 into the response.
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MIN_IMAGE_BYTES: usize = 5000;
const UA: &str = "Mozilla/5.0 (compatible; SourceVerify/1.0; +https://sourceverify.app)";

pub async fn post(State(st): State<AppState>, req: Request) -> Response {
    let ip = client_ip(req.headers(), peer_addr(&req), st.config.trust_proxy);
    match handle(&st, req.into_body(), &ip).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn handle(st: &AppState, body: axum::body::Body, ip: &str) -> Result<Response, ApiError> {
    // Not rate limited in the Next.js version; an unauthenticated fetch proxy needs a cap.
    enforce_rate_limit(&st.extract_limiter, ip, &HeaderMap::new())?;

    let raw = to_bytes(body, SMALL_BODY_LIMIT)
        .await
        .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"))?;
    let v: Value = serde_json::from_slice(&raw).map_err(|_| ApiError::bad_request("Invalid JSON body"))?;
    let url = v.get("url").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if url.is_empty() {
        return Err(ApiError::bad_request("URL is required"));
    }
    let parsed = Url::parse(url).map_err(|_| ApiError::bad_request("Invalid URL format"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request("Only HTTP/HTTPS URLs are supported"));
    }
    if !is_allowed_domain(&parsed, &st.config.extra_allowed_domains) {
        return Err(ApiError::bad_request(
            "Unsupported platform. Supported: YouTube, Facebook, TikTok, Instagram, X/Twitter, Reddit, Pinterest, LinkedIn, Flickr, Imgur, Vimeo, Bilibili, Weibo, Threads",
        ));
    }
    check_url(&parsed, st.config.allow_private_upstreams).map_err(ApiError::bad_request)?;

    let mut resp = st
        .fetch_client
        .get(parsed.as_str())
        .header(header::USER_AGENT, UA)
        .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*")
        .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|e| {
            let msg = if e.is_timeout() { "Request timed out" } else { "Failed to fetch URL" };
            ApiError::new(StatusCode::BAD_GATEWAY, msg)
        })?;
    if !resp.status().is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("Failed to fetch page (HTTP {})", resp.status().as_u16()),
        ));
    }

    // Stream at most MAX_HTML_BYTES instead of buffering the whole page.
    let mut html_bytes: Vec<u8> = Vec::new();
    while html_bytes.len() < MAX_HTML_BYTES {
        match resp.chunk().await {
            Ok(Some(c)) => html_bytes.extend_from_slice(&c),
            Ok(None) | Err(_) => break,
        }
    }
    html_bytes.truncate(MAX_HTML_BYTES);
    drop(resp);
    let html = String::from_utf8_lossy(&html_bytes);

    let media = extract_media_from_html(&html, &parsed);
    if media.images.is_empty() && media.videos.is_empty() {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "No images or videos found on this page"));
    }

    let mut media_data = Value::Null;
    for img_url in media.images.iter().take(3) {
        if let Some(d) = fetch_image(st, img_url, &parsed, &media.site_name).await {
            media_data = d;
            break;
        }
    }

    Ok(json_response(
        StatusCode::OK,
        &json!({
            "success": true,
            "title": media.title,
            "description": media.description,
            "siteName": media.site_name,
            "images": media.images,
            "videos": media.videos,
            "media": media_data,
        }),
    ))
}

async fn fetch_image(st: &AppState, img_url: &str, page: &Url, site_name: &str) -> Option<Value> {
    let u = Url::parse(img_url).ok()?;
    check_url(&u, st.config.allow_private_upstreams).ok()?;
    let mut r = st
        .fetch_client
        .get(u.as_str())
        .header(header::USER_AGENT, "Mozilla/5.0 (compatible; SourceVerify/1.0)")
        .header(header::REFERER, page.origin().ascii_serialization())
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    let content_type = r
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_owned();
    if !content_type.starts_with("image/") {
        return None;
    }
    if r.content_length().is_some_and(|n| n > MAX_IMAGE_BYTES as u64) {
        return None;
    }
    let mut buf: Vec<u8> = Vec::new();
    loop {
        match r.chunk().await {
            Ok(Some(c)) => {
                if buf.len() + c.len() > MAX_IMAGE_BYTES {
                    return None;
                }
                buf.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    if buf.len() < MIN_IMAGE_BYTES {
        return None; // icons / tracking pixels
    }
    let ext = if content_type.contains("png") {
        "png"
    } else if content_type.contains("webp") {
        "webp"
    } else {
        "jpg"
    };
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = sanitize_name(if site_name.is_empty() { "social" } else { site_name });
    Some(json!({
        "type": "image",
        "url": img_url,
        "base64": format!("data:{content_type};base64,{}", base64::engine::general_purpose::STANDARD.encode(&buf)),
        "mimeType": content_type,
        "fileName": format!("{name}_{ts}.{ext}"),
    }))
}
