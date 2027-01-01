use crate::AppState;
use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

/// Indicates that the backend process is running and able to serve requests.
#[utoipa::path(
    get,
    path = "/health/live",
    summary = "Check liveness",
    responses(
        (status = 200, description = "The backend process is alive")
    ),
    tag = "HEALTH"
)]
pub async fn liveness_handler() -> Response {
    ([(header::CACHE_CONTROL, "no-store")], "OK").into_response()
}

/// Checks dependencies required for the backend to serve requests.
#[utoipa::path(
    get,
    path = "/health/ready",
    summary = "Check readiness",
    responses(
        (status = 200, description = "The backend is ready"),
        (status = 503, description = "A required dependency is unavailable")
    ),
    tag = "HEALTH"
)]
pub async fn readiness_handler(State(state): State<AppState>) -> Response {
    match state.readiness.check().await {
        Ok(()) => ([(header::CACHE_CONTROL, "no-store")], "OK").into_response(),
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "readiness check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, "no-store")],
                "Service unavailable",
            )
                .into_response()
        }
    }
}
