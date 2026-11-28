mod common;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    routing::get,
    Json, Router,
};
use common::*;
use serde_json::{json, Value};
use sourceverify_server::config::Config;
use std::collections::HashMap;

fn req(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(uri).header("x-real-ip", "9.9.9.9")
}

fn key(st: &sourceverify_server::AppState) -> String {
    st.keys.create_or_get("gid", "u@example.com", "U", "").unwrap().0.api_key
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn multipart(name: &str, filename: &str, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = "XBOUNDARYX";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

// ---------------------------------------------------------------- health / headers

#[tokio::test]
async fn healthz_ok() {
    let (app, _) = app(test_config());
    let r = send(&app, req("GET", "/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["status"], "ok");
}

#[tokio::test]
async fn security_headers_on_every_kind_of_response() {
    let (app, _) = app(test_config());
    for (m, uri) in [
        ("GET", "/healthz"),
        ("GET", "/"),
        ("GET", "/about"),
        ("GET", "/missing"),
        ("GET", "/api/nope"),
        ("POST", "/api/analyze"),
        ("POST", "/api/auth"),
        ("POST", "/"),
        ("GET", "/api/auth/callback/google"),
    ] {
        let r = send(&app, req(m, uri).body(Body::empty()).unwrap()).await;
        for (k, v) in sourceverify_server::http::SECURITY_HEADERS {
            let got = r.headers().get(*k).unwrap_or_else(|| panic!("{k} missing on {m} {uri}"));
            // The OAuth callback page sets its own stricter CSP.
            if *k == "content-security-policy" && uri.contains("callback") {
                continue;
            }
            assert_eq!(got, *v, "{k} on {m} {uri}");
        }
    }
}

// ---------------------------------------------------------------- static files

#[tokio::test]
async fn static_serving() {
    let (app, _) = app(test_config());
    let r = send(&app, req("GET", "/").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(body_bytes(r).await, b"<html>home</html>");

    let r = send(&app, req("GET", "/about").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(body_bytes(r).await, b"<html>about</html>");

    let r = send(&app, req("GET", "/_next/static/app.js").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");

    let r = send(&app, req("GET", "/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 404);
    assert_eq!(body_bytes(r).await, b"<html>nope</html>");

    let r = send(&app, req("HEAD", "/about").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn static_rejects_traversal_and_bad_methods() {
    let (app, _) = app(test_config());
    for uri in ["/../secret.txt", "/%2e%2e/secret.txt", "/..%2fsecret.txt", "/_next/../../secret.txt", "/%252e%252e/secret.txt"] {
        let r = send(&app, req("GET", uri).body(Body::empty()).unwrap()).await;
        let status = r.status();
        let body = body_bytes(r).await;
        assert!(!String::from_utf8_lossy(&body).contains("top secret"), "{uri} leaked");
        assert_ne!(status, 200, "{uri}");
    }
    let r = send(&app, req("POST", "/about").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers()[header::ALLOW], "GET, HEAD");
    let r = send(&app, req("DELETE", "/api/analyze").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn unknown_api_is_json_404() {
    let (app, _) = app(test_config());
    let r = send(&app, req("GET", "/api/whatever").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 404);
    assert!(json(r).await["error"].is_string());
}

#[tokio::test]
async fn weird_uris_do_not_panic() {
    let (app, _) = app(test_config());
    for uri in ["/%00", "/%ff%fe", "/a%2Fb", "//", "/about%20", "/?q=%zz", "/api/%00"] {
        let r = send(&app, req("GET", uri).body(Body::empty()).unwrap()).await;
        assert!(r.status().as_u16() < 500, "{uri} -> {}", r.status());
    }
}

// ---------------------------------------------------------------- callback

#[tokio::test]
async fn callback_page_escapes_origin() {
    let mut cfg = test_config();
    cfg.public_origin = Some("https://sv.example".into());
    let (a, _) = app(cfg);
    let r = send(&a, req("GET", "/api/auth/callback/google").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    let body = String::from_utf8(body_bytes(r).await).unwrap();
    assert!(body.contains("https://sv.example"));
    assert!(body.contains("id_token"));

    // A hostile Host header must never end up in the script.
    let (a, _) = app(test_config());
    let r = send(
        &a,
        req("GET", "/api/auth/callback/google")
            .header("host", "evil.com\"</script><script>alert(1)")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let body = String::from_utf8(body_bytes(r).await).unwrap();
    assert!(!body.contains("alert(1)"));
}

// ---------------------------------------------------------------- CORS

#[tokio::test]
async fn cors_and_preflight() {
    let (app, _) = app(test_config());
    let r = send(&app, req("OPTIONS", "/api/analyze").header("origin", "https://sourceverify.app").body(Body::empty()).unwrap()).await;
    assert!(r.status().is_success());
    assert_eq!(r.headers()["access-control-allow-origin"], "https://sourceverify.app");

    let r = send(&app, req("OPTIONS", "/api/analyze").header("origin", "https://evil.example").body(Body::empty()).unwrap()).await;
    assert!(r.headers().get("access-control-allow-origin").is_none());

    // errors carry CORS too
    let r = send(&app, req("POST", "/api/analyze").header("origin", "https://sourceverify.app").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status(), 401);
    assert_eq!(r.headers()["access-control-allow-origin"], "https://sourceverify.app");
}

// ---------------------------------------------------------------- analyze

#[tokio::test]
async fn analyze_requires_valid_key() {
    let (app, _) = app(test_config());
    let r = send(&app, req("POST", "/api/analyze").body(Body::from(png(8, 8))).unwrap()).await;
    assert_eq!(r.status(), 401);
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", "sv_bogus").body(Body::from(png(8, 8))).unwrap()).await;
    assert_eq!(r.status(), 403);
    let r = send(&app, req("POST", "/api/analyze").header("authorization", "Bearer ").body(Body::empty()).unwrap()).await;
    assert!(matches!(r.status().as_u16(), 401 | 403));
}

#[tokio::test]
async fn analyze_raw_multipart_json() {
    let (app, st) = app(test_config());
    let k = key(&st);
    let img = png(64, 48);

    let r = send(&app, req("POST", "/api/analyze").header("authorization", format!("Bearer {k}")).body(Body::from(img.clone())).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert!(r.headers().contains_key("x-ratelimit-remaining"));
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    let j = json(r).await;
    assert_eq!(j["success"], true);
    assert_eq!(j["meta"]["apiVersion"], "v1");
    assert!(j["data"].is_object(), "{j}");
    let first = j["data"].clone();

    let (ct, body) = multipart("image", "photo.png", &img);
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).header("content-type", ct).body(Body::from(body)).unwrap()).await;
    assert_eq!(r.status(), 200);
    let j = json(r).await;
    assert_eq!(j["data"]["aiScore"], first["aiScore"]);

    let body = json!({ "image": format!("data:image/png;base64,{}", b64(&img)), "fileName": "x.png" }).to_string();
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).header("content-type", "application/json").body(Body::from(body)).unwrap()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(json(r).await["data"]["aiScore"], first["aiScore"]);
}

#[tokio::test]
async fn analyze_bad_inputs() {
    let (app, st) = app(test_config());
    let k = key(&st);
    let post = |ct: Option<&str>, body: Vec<u8>| {
        let mut b = req("POST", "/api/analyze").header("x-api-key", &k);
        if let Some(c) = ct {
            b = b.header("content-type", c);
        }
        b.body(Body::from(body)).unwrap()
    };
    assert_eq!(send(&app, post(None, vec![])).await.status(), 400);
    assert_eq!(send(&app, post(None, b"this is not an image at all".to_vec())).await.status(), 422);
    let mut p = png(64, 64);
    p.truncate(p.len() / 3);
    assert_eq!(send(&app, post(None, p)).await.status(), 422);
    assert_eq!(send(&app, post(Some("application/json"), b"{nope".to_vec())).await.status(), 400);
    assert_eq!(send(&app, post(Some("application/json"), b"{}".to_vec())).await.status(), 400);
    assert_eq!(send(&app, post(Some("application/json"), br#"{"image": 5}"#.to_vec())).await.status(), 400);
    // decodes to zero bytes
    assert_eq!(send(&app, post(Some("application/json"), br#"{"image": "!!!!"}"#.to_vec())).await.status(), 400);
    let garbage = json!({"image": b64(b"garbage garbage")}).to_string().into_bytes();
    assert_eq!(send(&app, post(Some("application/json"), garbage)).await.status(), 422);
    let (ct, body) = multipart("other", "a.png", &png(8, 8));
    assert_eq!(send(&app, post(Some(&ct), body)).await.status(), 400);
    let r = send(&app, post(Some("multipart/form-data; boundary=ZZ"), b"--ZZ\r\nbroken".to_vec())).await;
    assert!(r.status().is_client_error());
    let r = send(&app, post(Some("multipart/form-data"), b"x".to_vec())).await;
    assert!(r.status().is_client_error());
    let r = send(&app, post(None, vec![])).await;
    assert!(json(r).await["error"].is_string());
}

#[tokio::test]
async fn analyze_oversize_is_413() {
    let (app, st) = app(test_config());
    let k = key(&st);
    let big = vec![0u8; 11 * 1024 * 1024];
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).body(Body::from(big)).unwrap()).await;
    assert_eq!(r.status(), 413);
    let huge = vec![0u8; 16 * 1024 * 1024];
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).header("content-type", "application/json").body(Body::from(huge)).unwrap()).await;
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn analyze_decompression_bomb_rejected() {
    let mut cfg = test_config();
    cfg.max_decode_bytes = 1024 * 1024;
    let (app, st) = app(cfg);
    let k = key(&st);
    // 4000x4000 solid PNG: tiny on the wire, 64 MB decoded.
    let img = image::RgbaImage::from_pixel(4000, 4000, image::Rgba([10, 20, 30, 255]));
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    assert!(out.len() < 1_000_000);
    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).body(Body::from(out)).unwrap()).await;
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn analyze_tiny_and_extreme_shapes_do_not_panic() {
    let (app, st) = app(test_config());
    let k = key(&st);
    for (w, h) in [(1, 1), (1, 300), (300, 1), (2, 2), (3, 3)] {
        let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).body(Body::from(png(w, h))).unwrap()).await;
        assert_eq!(r.status(), 200, "{w}x{h}");
        assert_eq!(json(r).await["success"], true);
    }
}

#[tokio::test]
async fn rate_limit_returns_429_with_headers() {
    let mut cfg = test_config();
    cfg.rate_analyze = 2;
    let (app, st) = app(cfg);
    let k = key(&st);
    for i in 0..3 {
        let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).body(Body::from(png(8, 8))).unwrap()).await;
        if i < 2 {
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers()["x-ratelimit-limit"], "2");
        } else {
            assert_eq!(r.status(), 429);
            assert!(r.headers().contains_key("retry-after"));
            assert_eq!(r.headers()["x-ratelimit-remaining"], "0");
        }
    }
    let r = send(&app, Request::builder().method("POST").uri("/api/analyze").header("x-real-ip", "8.8.8.8").header("x-api-key", &k).body(Body::from(png(8, 8))).unwrap()).await;
    assert_eq!(r.status(), 200);
}

#[tokio::test]
async fn spoofed_forwarded_for_ignored_when_proxy_untrusted() {
    let mut cfg = test_config();
    cfg.rate_analyze = 1;
    cfg.trust_proxy = false;
    let (app, st) = app(cfg);
    let k = key(&st);
    let mut codes = vec![];
    for i in 0..3 {
        let r = send(
            &app,
            Request::builder()
                .method("POST")
                .uri("/api/analyze")
                .header("x-real-ip", format!("1.1.1.{i}"))
                .header("x-api-key", &k)
                .body(Body::from(png(8, 8)))
                .unwrap(),
        )
        .await;
        codes.push(r.status().as_u16());
    }
    assert_eq!(codes, vec![200, 429, 429]);
}

// ---------------------------------------------------------------- auth

async fn tokeninfo_mock() -> String {
    async fn h(uri: axum::http::Uri) -> (StatusCode, Json<Value>) {
        let q: HashMap<String, String> = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).into_owned().collect();
        match q.get("id_token").map(String::as_str) {
            Some("good") => (
                StatusCode::OK,
                Json(json!({"sub":"123","email":"a@b.c","name":"Ann","picture":"http://p/x.png","aud":"client-1","email_verified":"true"})),
            ),
            Some("unverified") => (StatusCode::OK, Json(json!({"sub":"1","email":"a@b.c","aud":"client-1","email_verified":"false"}))),
            Some("nosub") => (StatusCode::OK, Json(json!({"email":"a@b.c","aud":"client-1"}))),
            Some("badjson") => (StatusCode::OK, Json(json!("just a string"))),
            _ => (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_token"}))),
        }
    }
    let a = spawn(Router::new().route("/tokeninfo", get(h))).await;
    format!("http://{a}/tokeninfo")
}

fn auth_req(body: impl Into<Body>) -> Request<Body> {
    req("POST", "/api/auth").header("content-type", "application/json").body(body.into()).unwrap()
}

#[tokio::test]
async fn auth_flow() {
    let mut cfg = test_config();
    cfg.google_tokeninfo_url = tokeninfo_mock().await;
    cfg.google_client_id = Some("client-1".into());
    let (app, st) = app(cfg);

    let r = send(&app, auth_req(r#"{"credential":"good"}"#)).await;
    assert_eq!(r.status(), 200);
    let j = json(r).await;
    let k = j["data"]["apiKey"].as_str().unwrap().to_owned();
    assert!(k.starts_with("sv_") && k.len() == 51, "{k}");
    assert_eq!(j["data"]["email"], "a@b.c");
    assert_eq!(j["data"]["name"], "Ann");

    let r = send(&app, auth_req(r#"{"credential":"good"}"#)).await;
    assert_eq!(json(r).await["data"]["apiKey"], k);
    assert_eq!(st.keys.len(), 1);

    let r = send(&app, req("POST", "/api/analyze").header("x-api-key", &k).body(Body::from(png(16, 16))).unwrap()).await;
    assert_eq!(r.status(), 200);

    for (cred, code) in [("bad", 401), ("unverified", 401), ("nosub", 400), ("badjson", 401)] {
        let r = send(&app, auth_req(json!({"credential": cred}).to_string())).await;
        assert_eq!(r.status().as_u16(), code, "{cred}");
    }
}

#[tokio::test]
async fn auth_rejects_wrong_audience() {
    let mut cfg = test_config();
    cfg.google_tokeninfo_url = tokeninfo_mock().await;
    cfg.google_client_id = Some("other-client".into());
    let (app, st) = app(cfg);
    let r = send(&app, auth_req(r#"{"credential":"good"}"#)).await;
    assert_eq!(r.status(), 401);
    assert_eq!(st.keys.len(), 0);
}

#[tokio::test]
async fn auth_bad_requests() {
    let mut cfg = test_config();
    cfg.google_tokeninfo_url = tokeninfo_mock().await;
    let (app, _) = app(cfg);
    for body in ["", "{", "[]", "null", "{}", r#"{"credential":""}"#, r#"{"credential":null}"#, r#"{"credential":123}"#] {
        let r = send(&app, auth_req(body.to_owned())).await;
        assert_eq!(r.status(), 400, "{body:?}");
    }
    let long = json!({"credential": "x".repeat(5000)}).to_string();
    assert_eq!(send(&app, auth_req(long)).await.status(), 400);
    let huge = json!({"credential": "x".repeat(20_000)}).to_string();
    assert_eq!(send(&app, auth_req(huge)).await.status(), 413);
}

#[tokio::test]
async fn auth_upstream_down_is_502_not_panic() {
    let mut cfg = test_config();
    cfg.google_tokeninfo_url = "http://127.0.0.1:9/tokeninfo".into();
    let (app, _) = app(cfg);
    let r = send(&app, auth_req(r#"{"credential":"good"}"#)).await;
    assert_eq!(r.status(), 502);
}

#[tokio::test]
async fn auth_rate_limited() {
    let mut cfg = test_config();
    cfg.google_tokeninfo_url = tokeninfo_mock().await;
    cfg.rate_auth = 2;
    let (app, _) = app(cfg);
    let mut last = 0;
    for _ in 0..3 {
        last = send(&app, auth_req(r#"{"credential":"bad"}"#)).await.status().as_u16();
    }
    assert_eq!(last, 429);
}

// ---------------------------------------------------------------- extract-url

fn extract_req(url: &str) -> Request<Body> {
    req("POST", "/api/extract-url").header("content-type", "application/json").body(Body::from(json!({"url": url}).to_string())).unwrap()
}

fn extract_cfg() -> Config {
    let mut cfg = test_config();
    cfg.allow_private_upstreams = true;
    cfg.extra_allowed_domains = vec!["127.0.0.1".into()];
    cfg
}

#[tokio::test]
async fn extract_url_validation() {
    let (app, _) = app(test_config());
    for body in ["", "{", "{}", r#"{"url":""}"#, r#"{"url":"not a url"}"#, r#"{"url":5}"#] {
        let r = send(&app, req("POST", "/api/extract-url").body(Body::from(body.to_owned())).unwrap()).await;
        assert_eq!(r.status(), 400, "{body:?}");
    }
    for u in [
        "ftp://youtube.com/x",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "https://example.com/x",
        "https://evil.com/youtube.com",
        "https://youtube.com.evil.com/x",
        "http://localhost/x",
        "http://127.0.0.1/x",
        "http://169.254.169.254/latest/meta-data",
        "http://[::1]/",
        "http://10.0.0.1/",
        "http://2130706433/",
    ] {
        let r = send(&app, extract_url_req(u)).await;
        assert_eq!(r.status(), 400, "{u}");
    }
}

fn extract_url_req(u: &str) -> Request<Body> {
    extract_req(u)
}

#[tokio::test]
async fn extract_url_blocks_private_ip_even_if_domain_allowlisted() {
    let mut cfg = test_config();
    cfg.extra_allowed_domains = vec!["127.0.0.1".into(), "localhost".into()];
    let (app, _) = app(cfg);
    for u in ["http://127.0.0.1:1/x", "http://localhost:1/x"] {
        let r = send(&app, extract_req(u)).await;
        assert_eq!(r.status(), 400, "{u}");
    }
}

#[tokio::test]
async fn extract_url_happy_path() {
    let img = png(120, 120);
    assert!(img.len() > 5000);
    let tiny = png(2, 2);
    let big = img.clone();
    let router = Router::new()
        .route(
            "/page",
            get(|headers: axum::http::HeaderMap| async move {
                let host = headers.get("host").unwrap().to_str().unwrap().to_owned();
                axum::response::Html(format!(
                    r#"<html><head><title>T</title>
                    <meta property="og:title" content="Hello &amp; welcome">
                    <meta property="og:site_name" content="My Site">
                    <meta property="og:image" content="http://{host}/tiny.png">
                    <meta property="og:image" content="/big.png">
                    <meta property="og:description" content="desc"></head><body></body></html>"#
                ))
            }),
        )
        .route(
            "/tiny.png",
            get(move || {
                let t = tiny.clone();
                async move { ([(header::CONTENT_TYPE, "image/png")], t) }
            }),
        )
        .route(
            "/big.png",
            get(move || {
                let t = big.clone();
                async move { ([(header::CONTENT_TYPE, "image/png")], t) }
            }),
        );
    let addr = spawn(router).await;
    let (app, _) = app(extract_cfg());
    let r = send(&app, extract_req(&format!("http://{addr}/page"))).await;
    assert_eq!(r.status(), 200);
    let j = json(r).await;
    assert_eq!(j["success"], true);
    assert_eq!(j["title"], "Hello & welcome");
    assert_eq!(j["siteName"], "My Site");
    assert_eq!(j["images"].as_array().unwrap().len(), 2);
    assert_eq!(j["media"]["type"], "image");
    assert_eq!(j["media"]["mimeType"], "image/png");
    assert!(j["media"]["url"].as_str().unwrap().ends_with("/big.png"));
    assert!(j["media"]["base64"].as_str().unwrap().starts_with("data:image/png;base64,"));
    assert!(j["media"]["fileName"].as_str().unwrap().starts_with("My_Site_"), "{}", j["media"]["fileName"]);
}

#[tokio::test]
async fn extract_url_upstream_failures() {
    let router = Router::new()
        .route("/empty", get(|| async { axum::response::Html("<html><body>nothing</body></html>") }))
        .route("/err", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }))
        .route("/notimg", get(|| async { axum::response::Html(r#"<meta property="og:image" content="/empty">"#) }));
    let addr = spawn(router).await;
    let (app, _) = app(extract_cfg());
    assert_eq!(send(&app, extract_req(&format!("http://{addr}/empty"))).await.status(), 404);
    assert_eq!(send(&app, extract_req(&format!("http://{addr}/err"))).await.status(), 502);
    let r = send(&app, extract_req(&format!("http://{addr}/notimg"))).await;
    assert_eq!(r.status(), 200);
    assert!(json(r).await["media"].is_null());
    assert_eq!(send(&app, extract_req("http://127.0.0.1:9/x")).await.status(), 502);
}

#[tokio::test]
async fn extract_url_redirect_loop_is_clean_502() {
    let router = Router::new().route("/loop", get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/loop")], "") }));
    let addr = spawn(router).await;
    let (app, _) = app(extract_cfg());
    assert_eq!(send(&app, extract_req(&format!("http://{addr}/loop"))).await.status(), 502);
}

#[tokio::test]
async fn extract_url_rate_limited() {
    let mut cfg = test_config();
    cfg.rate_extract = 2;
    let (app, _) = app(cfg);
    let mut last = 0;
    for _ in 0..3 {
        last = send(&app, extract_req("https://example.com/")).await.status().as_u16();
    }
    assert_eq!(last, 429);
}

#[tokio::test]
async fn analyze_auth_bypass_attempts_all_rejected() {
    let (app, st) = app(test_config());
    let good = key(&st);
    let img = png(8, 8);
    // Credential variants that must NOT authenticate.
    let bad: Vec<(&str, String)> = vec![
        ("authorization", "Bearer".into()),
        ("authorization", "Bearer  ".into()),
        ("authorization", "Basic ".to_string() + &good),
        ("authorization", "Token ".to_string() + &good),
        ("authorization", format!("Bearer {good}x")),
        ("authorization", format!("Bearer {}", good.to_uppercase())),
        ("authorization", format!("Bearer {}", &good[..good.len() - 1])),
        ("authorization", format!("Bearer sv_ {good}")),
        ("x-api-key", "sv_".into()),
        ("x-api-key", "null".into()),
        ("x-api-key", "undefined".into()),
        ("x-api-key", format!("{good}\u{0}")),
        ("x-api-key", format!("{good},{good}")),
        ("x-api-key", good.to_uppercase()),
        ("x-api-key", "x".repeat(5000)),
    ];
    for (h, v) in bad {
        let Ok(hv) = axum::http::HeaderValue::from_str(&v) else { continue };
        let r = send(&app, req("POST", "/api/analyze").header(h, hv).body(Body::from(img.clone())).unwrap()).await;
        assert!(matches!(r.status().as_u16(), 401 | 403), "{h}: {v:.40} -> {}", r.status());
    }
    // Path / method variants must never reach the handler unauthenticated.
    for (m, uri) in [
        ("POST", "/api/analyze/"), ("POST", "/API/analyze"), ("POST", "/api//analyze"), ("POST", "/api/analyze/."),
        ("POST", "/api/%61nalyze"), ("POST", "/api/analyze%2f"), ("GET", "/api/analyze"), ("PUT", "/api/analyze"), ("PATCH", "/api/analyze"),
    ] {
        let r = send(&app, req(m, uri).body(Body::from(img.clone())).unwrap()).await;
        assert!(matches!(r.status().as_u16(), 401 | 403 | 404 | 405), "{m} {uri} -> {}", r.status());
        assert_ne!(r.status(), 200, "{m} {uri}");
    }
    // Method override headers are ignored: a GET stays a GET.
    for h in ["x-http-method-override", "x-http-method", "x-method-override"] {
        let r = send(&app, req("GET", "/api/analyze").header(h, "POST").body(Body::from(img.clone())).unwrap()).await;
        assert_eq!(r.status(), 405, "{h}");
    }
    // Sanity: the genuine key still works, in both header forms and case-insensitive scheme.
    for (h, v) in [("x-api-key", good.clone()), ("authorization", format!("Bearer {good}")), ("authorization", format!("bearer {good}"))] {
        let r = send(&app, req("POST", "/api/analyze").header(h, v).body(Body::from(img.clone())).unwrap()).await;
        assert_eq!(r.status(), 200, "{h}");
    }
}
