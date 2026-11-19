use axum::{
    http::{header::CACHE_CONTROL, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use deploy_core::boundary::BoundaryError;

pub type Result<T, E = Error> = std::result::Result<T, E>;
#[derive(Debug)]
pub struct Error {
    pub status: StatusCode,
    pub body: BoundaryError,
}
impl Error {
    pub fn new(status: StatusCode, code: &str, stage: &str, message: &str) -> Self {
        Self {
            status,
            body: BoundaryError {
                code: code.into(),
                stage: stage.into(),
                message: message.into(),
                details: Default::default(),
            },
        }
    }
    pub fn protocol() -> Self {
        Self::new(
            StatusCode::UPGRADE_REQUIRED,
            "protocol_version_unsupported",
            "authorization",
            "Website protocol revision 1 is required",
        )
    }
    pub fn obsolete_branch() -> Self {
        let mut error = Self::new(
            StatusCode::CONFLICT,
            "branch_unavailable",
            "authorization",
            "Publication branch is unavailable",
        );
        error.body.details.insert("reason".into(), "obsolete_branch".into());
        error
    }
    pub fn invalid() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "transfer",
            "Invalid upload request",
        )
    }
    pub fn storage(_: impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_unavailable",
            "transfer",
            "Upload storage is unavailable",
        )
    }
    pub fn missing() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "upload_not_found",
            "authorization",
            "Upload not found",
        )
    }
    pub fn expired() -> Self {
        Self::new(
            StatusCode::GONE,
            "upload_expired",
            "transfer",
            "Upload is closed or expired",
        )
    }
    pub fn limit() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "upload_limit",
            "transfer",
            "Upload resource limit exceeded",
        )
    }
    pub fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "authorization_unavailable",
            "authorization",
            "Dash authorization is unavailable",
        )
    }
    pub fn conflict(code: &str) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            code,
            "authorization",
            "Upload binding no longer matches authorization",
        )
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.status,
            [(CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({"version":1,"error":self.body})),
        )
            .into_response()
    }
}
