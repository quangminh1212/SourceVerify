//! Runtime configuration, read from environment variables (names only; values never logged).

use std::path::PathBuf;
use std::time::Duration;

pub const DEFAULT_ALLOWED_ORIGINS: &[&str] = &[
    "https://sourceverify.app",
    "http://localhost:3000",
    "http://localhost:3001",
    "http://127.0.0.1:3000",
];

#[derive(Debug, Clone)]
pub struct Config {
    /// `BIND_HOST` (default 127.0.0.1; the server sits behind nginx).
    pub bind_host: String,
    /// `PORT` (default 3000).
    pub port: u16,
    /// `STATIC_DIR`: directory with the Next.js static export (default `./out`).
    pub static_dir: PathBuf,
    /// `API_KEYS_PATH`: JSON file for issued API keys (default `./.api-keys.json`).
    /// `None` keeps keys in memory only (used by tests).
    pub keys_path: Option<PathBuf>,
    /// `ALLOWED_ORIGINS`: comma separated CORS allow-list.
    pub allowed_origins: Vec<String>,
    /// `GOOGLE_CLIENT_ID` (falls back to `NEXT_PUBLIC_GOOGLE_CLIENT_ID`): expected `aud` of ID tokens.
    pub google_client_id: Option<String>,
    /// `GOOGLE_TOKENINFO_URL`: token verification endpoint.
    pub google_tokeninfo_url: String,
    /// `PUBLIC_ORIGIN`: origin used for the OAuth popup postMessage target.
    pub public_origin: Option<String>,
    /// `MAX_DECODE_MB`: cap on decoded image memory per analysis (default 128).
    pub max_decode_bytes: usize,
    /// `ANALYZE_CONCURRENCY`: parallel analyses (default: CPU count, max 4).
    pub analyze_concurrency: usize,
    /// `REQUEST_TIMEOUT_SECS`: per-request timeout for API routes (default 30).
    pub request_timeout: Duration,
    /// `SHUTDOWN_TIMEOUT_SECS`: grace period for in-flight requests (default 10).
    pub shutdown_timeout: Duration,
    /// `EXTRA_ALLOWED_DOMAINS`: extra comma separated hosts for /api/extract-url.
    pub extra_allowed_domains: Vec<String>,
    /// `TRUST_PROXY` (default true): take the client IP from X-Real-IP / X-Forwarded-For.
    pub trust_proxy: bool,
    /// `RATE_LIMIT_ANALYZE` / `RATE_LIMIT_AUTH` / `RATE_LIMIT_EXTRACT`: requests per window.
    pub rate_analyze: u32,
    pub rate_auth: u32,
    pub rate_extract: u32,
    /// `RATE_LIMIT_WINDOW_SECS` (default 60).
    pub rate_window: Duration,
    /// `LOG_LEVEL` (error|warn|info|debug|trace, default info).
    pub log_level: String,
    /// Test hook, deliberately NOT settable from the environment: lets outbound
    /// fetches reach loopback mock upstreams.
    pub allow_private_upstreams: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_host: "127.0.0.1".into(),
            port: 3000,
            static_dir: PathBuf::from("./out"),
            keys_path: Some(PathBuf::from("./.api-keys.json")),
            allowed_origins: DEFAULT_ALLOWED_ORIGINS.iter().map(|s| (*s).to_owned()).collect(),
            google_client_id: None,
            google_tokeninfo_url: "https://oauth2.googleapis.com/tokeninfo".into(),
            public_origin: None,
            max_decode_bytes: 128 * 1024 * 1024,
            analyze_concurrency: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4),
            request_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(10),
            extra_allowed_domains: Vec::new(),
            trust_proxy: true,
            rate_analyze: 30,
            rate_auth: 10,
            rate_extract: 20,
            rate_window: Duration::from_secs(60),
            log_level: "info".into(),
            allow_private_upstreams: false,
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    env(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn env_list(name: &str) -> Option<Vec<String>> {
    env(name).map(|v| {
        v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()
    })
}

impl Config {
    pub fn from_env() -> Self {
        let d = Self::default();
        Self {
            bind_host: env("BIND_HOST").unwrap_or(d.bind_host),
            port: env_parse("PORT", d.port),
            static_dir: env("STATIC_DIR").map(PathBuf::from).unwrap_or(d.static_dir),
            keys_path: Some(env("API_KEYS_PATH").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("./.api-keys.json"))),
            allowed_origins: env_list("ALLOWED_ORIGINS").unwrap_or(d.allowed_origins),
            google_client_id: env("GOOGLE_CLIENT_ID").or_else(|| env("NEXT_PUBLIC_GOOGLE_CLIENT_ID")),
            google_tokeninfo_url: env("GOOGLE_TOKENINFO_URL").unwrap_or(d.google_tokeninfo_url),
            public_origin: env("PUBLIC_ORIGIN").map(|s| s.trim_end_matches('/').to_owned()),
            max_decode_bytes: env_parse::<usize>("MAX_DECODE_MB", 128).clamp(1, 4096) * 1024 * 1024,
            analyze_concurrency: env_parse::<usize>("ANALYZE_CONCURRENCY", d.analyze_concurrency).clamp(1, 64),
            request_timeout: Duration::from_secs(env_parse::<u64>("REQUEST_TIMEOUT_SECS", 30).clamp(1, 600)),
            shutdown_timeout: Duration::from_secs(env_parse::<u64>("SHUTDOWN_TIMEOUT_SECS", 10).clamp(0, 600)),
            extra_allowed_domains: env_list("EXTRA_ALLOWED_DOMAINS").unwrap_or_default(),
            trust_proxy: env("TRUST_PROXY").map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no")).unwrap_or(true),
            rate_analyze: env_parse("RATE_LIMIT_ANALYZE", d.rate_analyze).max(1),
            rate_auth: env_parse("RATE_LIMIT_AUTH", d.rate_auth).max(1),
            rate_extract: env_parse("RATE_LIMIT_EXTRACT", d.rate_extract).max(1),
            rate_window: Duration::from_secs(env_parse::<u64>("RATE_LIMIT_WINDOW_SECS", 60).clamp(1, 86_400)),
            log_level: env("LOG_LEVEL").unwrap_or(d.log_level),
            allow_private_upstreams: false,
        }
    }
}
