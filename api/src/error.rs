use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// `code` is for the frontend, `message` is shown to people as is.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }
    pub fn slot_taken() -> Self {
        Self::new(StatusCode::CONFLICT, "slot_taken", "Ten termin jest już zajęty. Wybierz inny.")
    }
    pub fn not_active() -> Self {
        Self::new(StatusCode::CONFLICT, "not_active", "Ta wizyta już się odbyła lub jest odwołana.")
    }
    fn database(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "database error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Coś nie działa po naszej stronie. Spróbuj za chwilę albo zadzwoń.",
        )
    }
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error
            && db.constraint() == Some("bookings_no_overlap")
        {
            return Self::slot_taken();
        }
        Self::database(error)
    }
}

impl From<firestore::errors::FirestoreError> for ApiError {
    fn from(error: firestore::errors::FirestoreError) -> Self {
        Self::database(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "code": self.code, "message": self.message }))).into_response()
    }
}
