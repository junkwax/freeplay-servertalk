use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Unauthorized: {0}")]
    Unauthorized(String),
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Bad request: {0}")]
    BadRequest(String),
    /// The client is older than the release matchmaking requires.
    #[error("Upgrade required: {message}")]
    UpgradeRequired {
        message: String,
        latest_version: String,
        download_url: String,
    },
    #[error("Internal error: {0}")]
    Internal(#[from] anyhow::Error),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if let AppError::UpgradeRequired {
            message,
            latest_version,
            download_url,
        } = self
        {
            // 426, not 403: older clients treat 401/403 as a dead login and
            // would hide this message behind a re-auth prompt.
            return (
                StatusCode::UPGRADE_REQUIRED,
                Json(json!({
                    "error": message,
                    "upgrade_required": true,
                    "latest_version": latest_version,
                    "download_url": download_url,
                })),
            )
                .into_response();
        }
        let (status, message) = match &self {
            AppError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m.clone()),
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, m.clone()),
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m.clone()),
            AppError::UpgradeRequired { .. } => unreachable!("handled above"),
            AppError::Internal(e) => {
                tracing::error!("Internal error: {:?}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
