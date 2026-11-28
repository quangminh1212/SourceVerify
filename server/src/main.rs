use std::net::SocketAddr;
use std::process::ExitCode;

use sourceverify_server::{build_router, config::Config, Inner};
use tracing::{error, info, warn};

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    info!("shutdown signal received, draining connections");
}

#[tokio::main]
async fn main() -> ExitCode {
    let config = Config::from_env();
    let level = config.log_level.parse::<tracing::Level>().unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt().with_max_level(level).with_target(false).init();

    let addr: SocketAddr = match format!("{}:{}", config.bind_host, config.port).parse() {
        Ok(a) => a,
        Err(e) => {
            error!("invalid BIND_HOST/PORT: {e}");
            return ExitCode::from(2);
        }
    };
    if config.google_client_id.is_none() {
        warn!("GOOGLE_CLIENT_ID not set: /api/auth will accept ID tokens issued to any Google client");
    }
    if !config.static_dir.is_dir() {
        warn!("STATIC_DIR {} does not exist; only /healthz and /api/* will work", config.static_dir.display());
    }
    let shutdown_timeout = config.shutdown_timeout;

    let state = match Inner::build(config) {
        Ok(s) => s,
        Err(e) => {
            error!("failed to initialise HTTP clients: {e}");
            return ExitCode::from(1);
        }
    };
    let keys = state.keys.clone();
    let app = build_router(state);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("cannot bind {addr}: {e}");
            return ExitCode::from(1);
        }
    };
    info!("listening on http://{addr}");

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = tx.send(());
    });
    let mut server = std::pin::pin!(std::future::IntoFuture::into_future(server));

    let code = tokio::select! {
        r = &mut server => match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => { error!("server error: {e}"); ExitCode::from(1) }
        },
        // After the signal, give in-flight requests a bounded time to finish.
        _ = async { let _ = rx.await; tokio::time::sleep(shutdown_timeout).await; } => {
            warn!("shutdown timeout reached, closing remaining connections");
            ExitCode::SUCCESS
        }
    };

    keys.save().await;
    info!("bye");
    code
}
