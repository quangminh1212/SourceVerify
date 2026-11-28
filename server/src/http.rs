//! HTTP plumbing shared by routes: CORS, client IP, security headers, rate-limit headers.

use std::net::SocketAddr;

use axum::{
    extract::ConnectInfo,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

use crate::{
    config::Config,
    error::ApiError,
    ratelimit::{Decision, RateLimiter},
};

/// Security headers, identical to the `headers()` block in `next.config.ts`
/// (the repo has no `vercel.json`; that block is the source of truth).
pub const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("x-xss-protection", "1; mode=block"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
    (
        "content-security-policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval' https://accounts.google.com https://apis.google.com; style-src 'self' 'unsafe-inline' https://accounts.google.com; img-src 'self' blob: data: https://*.googleusercontent.com https://img.youtube.com https://*.ytimg.com; media-src 'self' blob:; font-src 'self' https://fonts.gstatic.com; connect-src 'self' data: https://accounts.google.com https://oauth2.googleapis.com; frame-src https://accounts.google.com; frame-ancestors 'none'; base-uri 'self'; form-action 'self';",
    ),
    ("strict-transport-security", "max-age=63072000; includeSubDomains; preload"),
];

// ---------------------------------------------------------------------------------------
// CORS
// ---------------------------------------------------------------------------------------

pub fn is_origin_allowed(origin: Option<&str>, allowed: &[String]) -> bool {
    match origin {
        None => true, // same-origin requests carry no Origin header
        Some(o) => allowed.iter().any(|a| a == o),
    }
}

/// CORS headers for a request. `Access-Control-Allow-Origin` is only emitted for
/// allow-listed cross-origin requests.
pub fn cors_headers(req_headers: &HeaderMap, cfg: &Config) -> HeaderMap {
    let mut h = HeaderMap::new();
    let origin = req_headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(o) = origin {
        if is_origin_allowed(Some(o), &cfg.allowed_origins) {
            if let Ok(v) = HeaderValue::from_str(o) {
                h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
                h.insert(header::VARY, HeaderValue::from_static("Origin"));
            }
        }
    }
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST, OPTIONS"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, X-API-Key"),
    );
    h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    h
}

/// Handle an OPTIONS preflight for the CORS-enabled routes.
pub fn preflight(req_headers: &HeaderMap, cfg: &Config) -> Response {
    let origin = req_headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if req_headers.contains_key(header::ORIGIN) && !is_origin_allowed(origin, &cfg.allowed_origins) {
        return ApiError::new(StatusCode::FORBIDDEN, "Origin not allowed").into_response();
    }
    let mut resp = crate::error::json_response(StatusCode::OK, &serde_json::json!({}));
    resp.headers_mut().extend(cors_headers(req_headers, cfg));
    resp
}

// ---------------------------------------------------------------------------------------
// Client IP + rate limiting
// ---------------------------------------------------------------------------------------

/// Best-effort client identity for rate limiting.
///
/// Behind nginx (`TRUST_PROXY=true`): `X-Real-IP` (set by nginx from `$remote_addr`, not
/// client-spoofable), else the *rightmost* `X-Forwarded-For` entry (the one our proxy
/// appended). The Next.js version used the leftmost entry, which a client can forge.
pub fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>, trust_proxy: bool) -> String {
    if trust_proxy {
        if let Some(v) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
            let v = v.trim();
            if !v.is_empty() && v.len() <= 64 {
                return v.to_owned();
            }
        }
        if let Some(v) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(last) = v.rsplit(',').next() {
                let last = last.trim();
                if !last.is_empty() && last.len() <= 64 {
                    return last.to_owned();
                }
            }
        }
    }
    peer.map(|p| p.ip().to_string()).unwrap_or_else(|| "unknown".to_owned())
}

pub fn peer_addr(req: &axum::extract::Request) -> Option<SocketAddr> {
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0)
}

pub fn rate_limit_headers(limiter: &RateLimiter, ip: &str) -> Vec<(HeaderName, String)> {
    let current = limiter.peek(ip);
    let reset = unix_secs() + limiter.window.as_secs();
    vec![
        (HeaderName::from_static("x-ratelimit-limit"), limiter.max_requests.to_string()),
        (
            HeaderName::from_static("x-ratelimit-remaining"),
            limiter.max_requests.saturating_sub(current).to_string(),
        ),
        (HeaderName::from_static("x-ratelimit-reset"), reset.to_string()),
    ]
}

/// Returns a 429 error if the caller is over the limit.
pub fn enforce_rate_limit(limiter: &RateLimiter, ip: &str, cors: &HeaderMap) -> Result<(), ApiError> {
    match limiter.check(ip) {
        Decision::Allowed { .. } => Ok(()),
        Decision::Limited { retry_after } => {
            let secs = retry_after.as_secs_f64().ceil() as u64;
            let mut e = ApiError::with_body(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({
                    "error": "Too many requests",
                    "message": format!("Rate limit exceeded. Try again in {secs} seconds."),
                    "retryAfter": secs,
                }),
            )
            .header(header::RETRY_AFTER, secs.to_string())
            .header(HeaderName::from_static("x-ratelimit-limit"), limiter.max_requests.to_string())
            .header(HeaderName::from_static("x-ratelimit-remaining"), "0")
            .header(HeaderName::from_static("x-ratelimit-reset"), (unix_secs() + secs).to_string());
            for (k, v) in cors {
                if let Ok(s) = v.to_str() {
                    e = e.header(k.clone(), s);
                }
            }
            Err(e)
        }
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(HeaderName::from_static(k), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn client_ip_prefers_real_ip_then_rightmost_xff() {
        let h = hm(&[("x-real-ip", "9.9.9.9"), ("x-forwarded-for", "1.1.1.1, 2.2.2.2")]);
        assert_eq!(client_ip(&h, None, true), "9.9.9.9");
        let h = hm(&[("x-forwarded-for", "6.6.6.6, 2.2.2.2")]);
        assert_eq!(client_ip(&h, None, true), "2.2.2.2");
        assert_eq!(client_ip(&h, None, false), "unknown");
        let peer: SocketAddr = "10.0.0.5:1234".parse().unwrap();
        assert_eq!(client_ip(&h, Some(peer), false), "10.0.0.5");
    }

    #[test]
    fn origin_rules() {
        let allowed = vec!["https://a.test".to_owned()];
        assert!(is_origin_allowed(None, &allowed));
        assert!(is_origin_allowed(Some("https://a.test"), &allowed));
        assert!(!is_origin_allowed(Some("https://a.test.evil.com"), &allowed));
        assert!(!is_origin_allowed(Some("null"), &allowed));
    }
}
