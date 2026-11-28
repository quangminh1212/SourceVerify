use axum::{extract::State, http::StatusCode, response::Response};
use serde_json::json;

use crate::{error::json_response, AppState};

/// Liveness/readiness probe. Cheap: no I/O.
pub async fn healthz(State(st): State<AppState>) -> Response {
    json_response(
        StatusCode::OK,
        &json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION"), "keys": st.keys.len() }),
    )
}
