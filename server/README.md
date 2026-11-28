# SourceVerify server (Rust)

A small Rust server (axum 0.8 + tokio) that serves the **static export** of the Next.js UI and
re-implements the optional API routes:

| Route | Next.js source | Notes |
|---|---|---|
| `GET /healthz` | new | liveness, returns `{status, version, keys}` |
| `POST /api/analyze` | `src/app/api/analyze` | multipart (`image`), JSON (`{image: base64, fileName}`) or raw bytes; `X-API-Key` or `Authorization: Bearer` |
| `POST /api/auth` | `src/app/api/auth` | exchanges a Google ID token for an API key |
| `POST /api/extract-url` | `src/app/api/extract-url` | pulls og:image etc. from social pages |
| `GET /api/auth/callback/google` | auth callback page | postMessage bridge for the OAuth popup |
| everything else | static files | `/about` resolves to `about.html`, `/_next/static/*` is `immutable` |

The Next.js app is untouched; the Rust server is an alternative way to host it on a small box.
There are no external AI API calls in the original code, so none exist here (reqwest is used for
Google token verification and for `extract-url`).

## Build

```sh
cd server
cargo build --release          # target/release/sourceverify-server
cargo test                     # unit + integration + TS parity tests
cargo clippy --all-targets -- -D warnings
```

Release profile: `opt-level=3`, `lto`, `codegen-units=1`, `strip`, `panic=unwind`.
Panics inside request handlers or the blocking analysis pool are contained (the request fails
with 500) instead of killing the process; still run it under a supervisor (systemd `Restart=always`, below).

### Static UI

Next.js route handlers cannot be statically exported, so the export is built from a temporary
copy of the repo without `src/app/api` and with a minimal `output: "export"` config:

```sh
server/scripts/build-static-export.sh            # writes server/out
STATIC_DIR=server/out PORT=3000 server/target/release/sourceverify-server
```

The script has not been run in CI for this branch (it needs `node`, `pnpm` and network access);
treat it as a starting point and check that your pages export cleanly. The original
`next.config.ts` is not modified.

## Configuration (environment variables)

See `.env.example`. Values are never logged.

| Variable | Default | Purpose |
|---|---|---|
| `BIND_HOST` | `127.0.0.1` | listen address (no TLS; put nginx in front) |
| `PORT` | `3000` | listen port |
| `STATIC_DIR` | `./out` | static export directory |
| `API_KEYS_PATH` | `./.api-keys.json` | issued API keys (JSON, 0600, atomic writes) |
| `GOOGLE_CLIENT_ID` (or `NEXT_PUBLIC_GOOGLE_CLIENT_ID`) | unset | if set, ID tokens must have this `aud` |
| `GOOGLE_TOKENINFO_URL` | Google tokeninfo | token verification endpoint |
| `PUBLIC_ORIGIN` | from `Host` | origin for the OAuth popup postMessage |
| `ALLOWED_ORIGINS` | sourceverify.app + localhost | CORS allow-list |
| `EXTRA_ALLOWED_DOMAINS` | empty | extra hosts for `/api/extract-url` |
| `TRUST_PROXY` | `true` | use `X-Real-IP` / rightmost `X-Forwarded-For` for the client IP |
| `RATE_LIMIT_ANALYZE`, `RATE_LIMIT_AUTH`, `RATE_LIMIT_EXTRACT` | 30, 10, 20 | requests per window per client IP |
| `RATE_LIMIT_WINDOW_SECS` | `60` | window length |
| `MAX_DECODE_MB` | `128` | decoded-pixel memory cap per analysis (decompression bomb guard) |
| `ANALYZE_CONCURRENCY` | CPUs, max 4 | parallel analyses; others queue up to 10 s then get 503 |
| `REQUEST_TIMEOUT_SECS` | `30` | per-request timeout (408) |
| `SHUTDOWN_TIMEOUT_SECS` | `10` | drain time on SIGTERM/SIGINT |
| `LOG_LEVEL` | `info` | `error` .. `trace` |

## systemd

```ini
# /etc/systemd/system/sourceverify.service
[Unit]
Description=SourceVerify server
After=network.target

[Service]
User=sourceverify
WorkingDirectory=/opt/sourceverify
EnvironmentFile=/etc/sourceverify.env
ExecStart=/opt/sourceverify/sourceverify-server
Restart=always
RestartSec=1
TimeoutStopSec=15
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ReadWritePaths=/opt/sourceverify
MemoryMax=512M

[Install]
WantedBy=multi-user.target
```

## nginx

```nginx
server {
    listen 443 ssl http2;
    server_name sourceverify.example;
    # ssl_certificate / ssl_certificate_key ...

    client_max_body_size 16m;

    location / {
        proxy_pass http://127.0.0.1:3000;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $remote_addr;   # overwrite, do not append client values
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 40s;
    }
}
```

Set `X-Real-IP` / `X-Forwarded-For` from `$remote_addr` as above; with `TRUST_PROXY=true` the
app trusts them for rate limiting. If the app is reachable without nginx, set `TRUST_PROXY=false`.

## Behaviour notes

* Security headers match the `headers()` block of `next.config.ts` on every response.
* All errors are JSON (`{"error": ...}`) with the right status; user input never reaches `unwrap`.
* `/api/extract-url` blocks private, loopback, link-local and CGNAT addresses at DNS-resolution
  time (including after redirects), caps the page at 200 KB and images at 8 MB.
* Body limits: 15 MB for `/api/analyze` (images over 10 MB decoded get 413), 16 KB for the
  JSON endpoints.
* API keys are held in memory and flushed to `API_KEYS_PATH` periodically, on creation, and on
  graceful shutdown.

## Tests

* `tests/parity.rs`: runs the Rust signal math on deterministic pixels and compares scores,
  weights and verdicts with values produced by the original TypeScript analyzer
  (`tests/fixtures/gen_golden.mjs`, Node >= 22 with `--experimental-strip-types`).
* `tests/api.rs`: integration tests against the axum `Router` (tower `oneshot`) with mock
  upstreams for Google tokeninfo and social pages.

## Measurements (one dev machine, indicative only)

* Release binary: 4.48 MB (Linux x86_64, WSL2 Ubuntu 24.04), 3.86 MB (Windows).
* Idle RSS: 4.9 MB on Linux (VmRSS), 5.0 MB after 8 s of load; Windows working set 6.6 MB idle.
* Load (Windows native, `scripts/loadtest.mjs`, 64 keep-alive connections, 8 s): `/healthz`
  about 3.8k req/s (p50 15 ms, p99 41 ms); `/` static file about 1.7k req/s. These numbers are
  limited by the single-threaded Node load generator sharing the machine, not by the server;
  no oha/wrk/bombardier was available. Peak working set under load 12.9 MB.
* `/api/analyze` cost is dominated by image decoding and the signal math; concurrency is bounded
  by `ANALYZE_CONCURRENCY`. It was not load tested.
