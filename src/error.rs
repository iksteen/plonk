use actix_web::http::StatusCode;

/// Application error carrying the HTTP status to answer with.
#[derive(Debug)]
pub struct AppError {
    pub status: StatusCode,
    pub message: String,
}

pub type Result<T, E = AppError> = std::result::Result<T, E>;

impl AppError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        AppError { status: StatusCode::NOT_FOUND, message: msg.into() }
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        AppError { status: StatusCode::BAD_REQUEST, message: msg.into() }
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        AppError { status: StatusCode::SERVICE_UNAVAILABLE, message: msg.into() }
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        AppError { status: StatusCode::INTERNAL_SERVER_ERROR, message: msg.into() }
    }
}

// `AppError` deliberately does not implement `std::error::Error`, which allows this blanket conversion.
impl<E: std::error::Error> From<E> for AppError {
    fn from(e: E) -> Self {
        AppError::internal(e.to_string())
    }
}
