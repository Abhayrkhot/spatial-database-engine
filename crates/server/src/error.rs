use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sdb_engine::EngineError;
use serde_json::{Value, json};

/// An API error, rendered as RFC 9457 `application/problem+json`.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    /// Stable machine-readable code, also used in the problem `type`.
    pub code: &'static str,
    pub detail: String,
    /// Extra members merged into the problem object (validation issues, batch results).
    pub extra: Option<Value>,
    pub retry_after: Option<u32>,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        ApiError { status, code, detail: detail.into(), extra: None, retry_after: None }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", detail)
    }

    #[must_use]
    pub fn with(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
    }
}

impl From<EngineError> for ApiError {
    fn from(e: EngineError) -> Self {
        let detail = e.to_string();
        match e {
            EngineError::NotReady => {
                ApiError { retry_after: Some(1), ..Self::new(StatusCode::SERVICE_UNAVAILABLE, "not_ready", detail) }
            }
            EngineError::CollectionNotFound(_) => Self::new(StatusCode::NOT_FOUND, "collection_not_found", detail),
            EngineError::CollectionExists(_) => Self::new(StatusCode::CONFLICT, "collection_exists", detail),
            EngineError::InvalidName(_) => Self::new(StatusCode::BAD_REQUEST, "invalid_name", detail),
            EngineError::Overloaded => {
                ApiError { retry_after: Some(1), ..Self::new(StatusCode::SERVICE_UNAVAILABLE, "overloaded", detail) }
            }
            EngineError::Unavailable(_) => {
                ApiError { retry_after: Some(5), ..Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", detail) }
            }
            EngineError::AtomicRollback { index, result } => Self::new(StatusCode::CONFLICT, "atomic_rollback", detail)
                .with(json!({"index": index, "result": result})),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({
            "type": format!("/problems/{}", self.code),
            "title": self.status.canonical_reason().unwrap_or("error"),
            "status": self.status.as_u16(),
            "code": self.code,
            "detail": self.detail,
        });
        if let (Some(Value::Object(extra)), Some(obj)) = (self.extra, body.as_object_mut()) {
            obj.extend(extra);
        }
        if self.status.is_server_error() {
            tracing::warn!(status = self.status.as_u16(), code = self.code, detail = %self.detail, "request failed");
        }
        let mut resp = (self.status, body.to_string()).into_response();
        resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
        if let Some(s) = self.retry_after {
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}
