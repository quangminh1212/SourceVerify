#![allow(dead_code)]
use axum::{body::Body, http::Request, response::Response, Router};
use http_body_util::BodyExt;
use serde_json::Value;
use sourceverify_server::{build_router, config::Config, AppState, Inner};
use tower::ServiceExt;

pub fn test_config() -> Config {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("sv-static-{}-{n}", std::process::id()));
    let public = root.join("public");
    std::fs::create_dir_all(public.join("_next/static")).unwrap();
    std::fs::write(public.join("index.html"), "<html>home</html>").unwrap();
    std::fs::write(public.join("about.html"), "<html>about</html>").unwrap();
    std::fs::write(public.join("404.html"), "<html>nope</html>").unwrap();
    std::fs::write(public.join("_next/static/app.js"), "console.log(1)").unwrap();
    // Sits next to (outside) the served directory: traversal must never reach it.
    std::fs::write(root.join("secret.txt"), "top secret").unwrap();
    Config { static_dir: public, keys_path: None, google_client_id: None, allow_private_upstreams: false, ..Config::default() }
}

pub fn app(cfg: Config) -> (Router, AppState) {
    let st = Inner::build(cfg).unwrap();
    (build_router(st.clone()), st)
}

pub async fn send(app: &Router, req: Request<Body>) -> Response {
    app.clone().oneshot(req).await.unwrap()
}

pub async fn body_bytes(resp: Response) -> Vec<u8> {
    resp.into_body().collect().await.unwrap().to_bytes().to_vec()
}

pub async fn json(resp: Response) -> Value {
    serde_json::from_slice(&body_bytes(resp).await).unwrap()
}

/// Noisy PNG, big enough to pass the 5000-byte "not an icon" check.
pub fn png(w: u32, h: u32) -> Vec<u8> {
    let mut img = image::RgbaImage::new(w, h);
    let mut s: u32 = 12345;
    for p in img.pixels_mut() {
        s = s.wrapping_mul(1664525).wrapping_add(1013904223);
        *p = image::Rgba([(s >> 24) as u8, (s >> 16) as u8, (s >> 8) as u8, 255]);
    }
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
    out
}

/// Spawn a mock upstream on 127.0.0.1:0 and return its address.
pub async fn spawn(router: Router) -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    a
}
