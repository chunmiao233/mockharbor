use std::fmt;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use hyper::{Response, StatusCode};

pub const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    BadRequest,
    NotFound,
    MethodNotAllowed,
    Conflict,
    BodyTooLarge,
    HeadersTooLarge,
    ResponseTooLarge,
}

impl ErrorCode {
    pub const fn status(self) -> StatusCode {
        match self {
            Self::BadRequest => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::Conflict => StatusCode::CONFLICT,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::HeadersTooLarge => StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            Self::ResponseTooLarge => StatusCode::INSUFFICIENT_STORAGE,
        }
    }

    pub const fn stable_code(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Conflict => "conflict",
            Self::BodyTooLarge => "body_too_large",
            Self::HeadersTooLarge => "headers_too_large",
            Self::ResponseTooLarge => "response_too_large",
        }
    }

    pub const fn default_message(self) -> &'static str {
        match self {
            Self::BadRequest => "Bad request",
            Self::NotFound => "Resource not found",
            Self::MethodNotAllowed => "Method not allowed",
            Self::Conflict => "Conflict",
            Self::BodyTooLarge => "Request body too large",
            Self::HeadersTooLarge => "Request headers too large",
            Self::ResponseTooLarge => "Response body too large",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApiError {
    code: ErrorCode,
    message: &'static str,
}

impl ApiError {
    pub const fn new(code: ErrorCode, message: &'static str) -> Self {
        Self { code, message }
    }

    pub const fn from_code(code: ErrorCode) -> Self {
        Self {
            code,
            message: code.default_message(),
        }
    }

    pub const fn bad_request(message: &'static str) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    pub const fn not_found(message: &'static str) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub const fn method_not_allowed(message: &'static str) -> Self {
        Self::new(ErrorCode::MethodNotAllowed, message)
    }

    pub const fn conflict(message: &'static str) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub const fn body_too_large(message: &'static str) -> Self {
        Self::new(ErrorCode::BodyTooLarge, message)
    }

    pub const fn headers_too_large(message: &'static str) -> Self {
        Self::new(ErrorCode::HeadersTooLarge, message)
    }

    pub const fn response_too_large(message: &'static str) -> Self {
        Self::new(ErrorCode::ResponseTooLarge, message)
    }

    pub const fn code(self) -> ErrorCode {
        self.code
    }

    pub const fn stable_code(self) -> &'static str {
        self.code.stable_code()
    }

    pub const fn message(self) -> &'static str {
        self.message
    }

    pub const fn status(self) -> StatusCode {
        self.code.status()
    }

    pub fn json_bytes(self) -> Bytes {
        let body = ErrorBody {
            error: self.code.stable_code(),
            message: self.message,
        };
        let encoded =
            serde_json::to_vec(&body).expect("serializing a fixed error payload cannot fail");
        Bytes::from(encoded)
    }

    pub fn into_response(self) -> Response<Full<Bytes>> {
        let status = self.status();
        let body = self.json_bytes();
        let content_length = body.len();
        let content_length_value = HeaderValue::from_str(&content_length.to_string())
            .expect("decimal content length is a valid header value");

        let mut response = Response::new(Full::new(body));
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON_CONTENT_TYPE));
        headers.insert(CONTENT_LENGTH, content_length_value);
        response
    }
}

#[derive(serde::Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    message: &'a str,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code.stable_code())?;
        f.write_str(": ")?;
        f.write_str(self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<ErrorCode> for ApiError {
    fn from(code: ErrorCode) -> Self {
        Self::from_code(code)
    }
}

impl From<ApiError> for Response<Full<Bytes>> {
    fn from(error: ApiError) -> Self {
        error.into_response()
    }
}

impl From<ErrorCode> for Response<Full<Bytes>> {
    fn from(code: ErrorCode) -> Self {
        ApiError::from_code(code).into_response()
    }
}

pub fn error_response(code: ErrorCode, message: &'static str) -> Response<Full<Bytes>> {
    ApiError::new(code, message).into_response()
}
