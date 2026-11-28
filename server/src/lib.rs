//! SourceVerify server: serves the static Next.js export and the optional API routes.

pub mod analyzer;
pub mod config;
pub mod error;
pub mod extract;
pub mod http;
pub mod keystore;
pub mod ratelimit;
pub mod routes;
pub mod util;

use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use tower::ServiceExt;
use tower_http::{
    limit::RequestBodyLimitLayer,
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
    set_status::SetStatus,
    timeout::TimeoutLayer,
};

use config::Config;
use keystore::KeyStore;
use ratelimit::RateLimiter;

/// Raw request body cap for `/api/analyze` (10 MB image, base64/multipart overhead included).
pub const ANALYZE_BODY_LIMIT: usize = 15 * 1024 * 1024;
/// Max decoded image size accepted by `/api/analyze`.
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Body cap for small JSON endpoints.
pub const SMALL_BODY_LIMIT: usize = 16 * 1024;

pub struct Inner {
    pub config: Config,
    pub keys: Arc<KeyStore>,
    pub analyze_limiter: RateLimiter,
    pub auth_limiter: RateLimiter,
    pub extract_limiter: RateLimiter,
    pub analyze_slots: tokio::sync::Semaphore,
    /// Client for fetching social pages / images (SSRF-guarded).
    pub fetch_client: reqwest::Client,
    /// Client for Google token verification (no redirects).
    pub google_client: reqwest::Client,
    pub serve: ServeDir<SetStatus<ServeFile>>,
}

pub type AppState = Arc<Inner>;

impl Inner {
    pub fn build(config: Config) -> Result<AppState, reqwest::Error> {
        let allow_private = config.allow_private_upstreams;
        let redirect = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if extract::check_url(attempt.url(), allow_private).is_err() {
                attempt.error("redirect target not allowed")
            } else {
                attempt.follow()
            }
        });
        let mut fetch = reqwest::Client::builder()
            .redirect(redirect)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(30));
        if !allow_private {
            fetch = fetch.dns_resolver(extract::public_resolver());
        }
        let google = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(8))
            .pool_max_idle_per_host(1)
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let not_found = ServeFile::new(config.static_dir.join("404.html"));
        let serve = ServeDir::new(&config.static_dir)
            .append_index_html_on_directories(true)
            .not_found_service(not_found);
        Ok(Arc::new(Inner {
            keys: Arc::new(KeyStore::new(config.keys_path.clone())),
            analyze_limiter: RateLimiter::new(config.rate_analyze, config.rate_window),
            auth_limiter: RateLimiter::new(config.rate_auth, config.rate_window),
            extract_limiter: RateLimiter::new(config.rate_extract, config.rate_window),
            analyze_slots: tokio::sync::Semaphore::new(config.analyze_concurrency),
            fetch_client: fetch.build()?,
            google_client: google,
            serve,
            config,
        }))
    }
}

fn hdr(name: &'static str, value: &'static str) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(HeaderName::from_static(name), HeaderValue::from_static(value))
}

pub fn build_router(state: AppState) -> Router {
    let t = state.config.request_timeout;
    let timeout = || TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, t);

    let analyze = Router::new()
        .route("/api/analyze", post(routes::analyze::post).options(routes::analyze::options))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(ANALYZE_BODY_LIMIT));
    let auth = Router::new()
        .route("/api/auth", post(routes::auth::post).options(routes::auth::options))
        .layer(RequestBodyLimitLayer::new(SMALL_BODY_LIMIT));
    let extract = Router::new()
        .route("/api/extract-url", post(routes::extract_url::post))
        .layer(RequestBodyLimitLayer::new(SMALL_BODY_LIMIT));

    let mut app = Router::new()
        .route("/healthz", get(routes::health::healthz))
        .route("/api/auth/callback/google", get(routes::callback::get))
        .merge(analyze)
        .merge(auth)
        .merge(extract)
        .fallback(fallback)
        .layer(timeout())
        .with_state(state);

    for (k, v) in http::SECURITY_HEADERS {
        // SECURITY_HEADERS entries are `'static`, so layers can borrow them directly.
        app = app.layer(hdr(k, v));
    }
    app
}

/// Everything that is not an API route: static export, with `/about` -> `about.html`.
async fn fallback(State(st): State<AppState>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    if path == "/api" || path.starts_with("/api/") {
        return error::ApiError::new(StatusCode::NOT_FOUND, "Not found").into_response();
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let mut r = StatusCode::METHOD_NOT_ALLOWED.into_response();
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return r;
    }

    let last = path.rsplit('/').next().unwrap_or("");
    if !path.ends_with('/') && !last.is_empty() && !last.contains('.') {
        // Next.js export writes `about.html` for `/about`.
        let pq = match req.uri().query() {
            Some(q) => format!("{path}.html?{q}"),
            None => format!("{path}.html"),
        };
        if let Ok(uri) = pq.parse::<axum::http::Uri>() {
            let mut b = Request::builder().method(req.method()).uri(uri);
            for (k, v) in req.headers() {
                b = b.header(k, v);
            }
            if let Ok(r2) = b.body(Body::empty()) {
                let Ok(resp) = st.serve.clone().oneshot(r2).await;
                if resp.status() != StatusCode::NOT_FOUND {
                    return finish_static(&path, resp.map(Body::new));
                }
            }
        }
    }
    match st.serve.clone().oneshot(req).await {
        Ok(resp) => finish_static(&path, resp.map(Body::new)),
        Err(e) => match e {},
    }
}

fn finish_static(path: &str, mut resp: Response) -> Response {
    if resp.status() == StatusCode::OK && path.starts_with("/_next/static/") {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    resp
}
