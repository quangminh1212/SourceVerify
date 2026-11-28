//! OAuth implicit-flow popup callback. Hash fragments never reach the server, so this
//! serves a tiny page whose script forwards `id_token` to `window.opener` via postMessage.

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};

use crate::AppState;

/// Only origins made of safe characters are ever embedded in the page.
fn valid_origin(o: &str) -> bool {
    let Some((scheme, host)) = o.split_once("://") else { return false };
    matches!(scheme, "http" | "https")
        && !host.is_empty()
        && host.len() <= 255
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn request_origin(headers: &HeaderMap, public: Option<&str>) -> Option<String> {
    if let Some(p) = public {
        return valid_origin(p).then(|| p.to_owned());
    }
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let scheme = match headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) {
        Some("https") => "https",
        _ => "http",
    };
    let o = format!("{scheme}://{host}");
    valid_origin(&o).then_some(o)
}

pub fn page(origin: &str) -> String {
    // JSON string literal is a valid JS string; also neutralise `</script>`.
    let lit = serde_json::to_string(origin).unwrap_or_else(|_| "\"\"".into()).replace('<', "\\u003c");
    format!(
        r#"<!DOCTYPE html>
<html>
<head><title>Signing in...</title></head>
<body>
<p style="font-family:system-ui;text-align:center;margin-top:40vh;color:#666">Signing in, please wait...</p>
<script>
(function() {{
    try {{
        var hash = window.location.hash.substring(1);
        var params = new URLSearchParams(hash);
        var idToken = params.get("id_token");
        if (idToken && window.opener) {{
            window.opener.postMessage({{ type: "google-auth", id_token: idToken }}, {lit});
        }}
    }} catch(e) {{
        console.error("Auth callback error:", e);
    }}
    setTimeout(function() {{ window.close(); }}, 500);
}})();
</script>
</body>
</html>"#
    )
}

pub async fn get(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let Some(origin) = request_origin(&headers, st.config.public_origin.as_deref()) else {
        let mut r = Response::new(axum::body::Body::from("Bad request"));
        *r.status_mut() = StatusCode::BAD_REQUEST;
        return r;
    };
    let mut resp = Response::new(axum::body::Body::from(page(&origin)));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'"),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_validation() {
        assert!(valid_origin("https://sourceverify.app"));
        assert!(valid_origin("http://localhost:3000"));
        assert!(!valid_origin("https://evil.com\"</script><script>alert(1)"));
        assert!(!valid_origin("javascript://x"));
        assert!(!valid_origin("https://"));
    }

    #[test]
    fn page_embeds_escaped_origin() {
        let p = page("https://a.test");
        assert!(p.contains("\"https://a.test\""));
        assert!(!page("https://a</script>").contains("</script>\""));
    }
}
