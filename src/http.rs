use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{
    HeaderMap, HeaderValue, CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, TRANSFER_ENCODING,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::api::{
    apply_cors_headers, finalize_error_response, handle_api, ApiOutcome, MAX_REQUEST_BODY_BYTES,
    MAX_RESPONSE_JSON_BYTES,
};
use crate::error::ApiError;
use crate::state::AppState;
use crate::static_files::{StaticFiles, MAX_STATIC_FILE_SIZE};

const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const HYPER_MAX_BUFFER_BYTES: usize = 256 * 1024;
const HYPER_MAX_HEADERS: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 100;
const IDLE_KEEP_ALIVE: Duration = Duration::from_secs(30);
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(4_500);

const HEADERS_TOO_LARGE_MESSAGE: &str = "Request headers exceed the 32 KiB limit";
const BODY_TOO_LARGE_MESSAGE: &str = "Request body exceeds the 8 MiB limit";
const BODY_MALFORMED_MESSAGE: &str = "Malformed or unsupported request body";
const RESPONSE_TOO_LARGE_MESSAGE: &str = "Response body exceeds the 8 MiB limit";
const STATIC_TOO_LARGE_MESSAGE: &str = "Static file too large";
const ROUTE_NOT_FOUND_MESSAGE: &str = "Route not found";

struct HttpState {
    app: AppState,
    static_files: Option<StaticFiles>,
}

impl HttpState {
    fn new(app: AppState) -> Self {
        let static_files = app
            .config()
            .static_dir()
            .map(|directory| StaticFiles::new(directory));
        Self { app, static_files }
    }
}

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl ConnectionPermit {
    fn try_acquire(active: Arc<AtomicUsize>) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_CONNECTIONS).then_some(current + 1)
            })
            .ok()?;
        Some(Self { active })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

pub async fn serve(listener: TcpListener, state: AppState) {
    serve_with_shutdown(listener, state, shutdown_signal()).await;
}

pub async fn serve_with_shutdown<F>(listener: TcpListener, state: AppState, shutdown: F)
where
    F: Future<Output = ()>,
{
    let http_state = Arc::new(HttpState::new(state));
    let active = Arc::new(AtomicUsize::new(0));
    let (shutdown_tx, _) = watch::channel(false);
    let mut connections = JoinSet::<()>::new();
    tokio::pin!(shutdown);

    loop {
        while connections.try_join_next().is_some() {}

        tokio::select! {
            _ = &mut shutdown => break,
            result = listener.accept() => {
                match result {
                    Ok((stream, _peer)) => {
                        let Some(permit) =
                            ConnectionPermit::try_acquire(Arc::clone(&active))
                        else {
                            continue;
                        };

                        let state = Arc::clone(&http_state);
                        let receiver = shutdown_tx.subscribe();
                        connections.spawn(async move {
                            let _permit = permit;
                            serve_one_connection(stream, state, receiver).await;
                        });
                    }
                    Err(error) => {
                        eprintln!("mockharbor: failed to accept connection: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    let _ = shutdown_tx.send(true);
    drop(listener);

    let drain = async {
        while connections.join_next().await.is_some() {}
    };

    if tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, drain)
        .await
        .is_err()
    {
        connections.abort_all();
    }
}

async fn serve_one_connection(
    stream: TcpStream,
    state: Arc<HttpState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let _ = stream.set_nodelay(true);
    let io = TokioIo::new(stream);
    let service = service_fn(move |request| {
        let state = Arc::clone(&state);
        async move {
            let response = process_request(state, request).await;
            Ok::<Response<Full<Bytes>>, Infallible>(response)
        }
    });

    let connection = http_builder().serve_connection(io, service);
    tokio::pin!(connection);

    tokio::select! {
        _ = connection.as_mut() => {}
        _ = wait_for_shutdown(&mut shutdown) => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

fn http_builder() -> http1::Builder {
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .half_close(true)
        .max_headers(HYPER_MAX_HEADERS)
        .max_buf_size(HYPER_MAX_BUFFER_BYTES)
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE_KEEP_ALIVE);
    builder
}

async fn process_request(
    state: Arc<HttpState>,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let head_only = parts.method == Method::HEAD;

    let delay = state.app.config().delay();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }

    if request_headers_too_large(&parts.headers) {
        let response = finalize_error_response(
            &state.app,
            ApiError::headers_too_large(HEADERS_TOO_LARGE_MESSAGE),
            head_only,
        );
        return force_close(response);
    }

    let request_body = match collect_request_body(&parts.headers, body).await {
        Ok(body) => body,
        Err(error) => {
            let response =
                finalize_error_response(&state.app, error.into_api_error(), head_only);
            return force_close(response);
        }
    };

    match handle_api(&state.app, &parts.method, &parts.uri, request_body) {
        ApiOutcome::Handled(response) => {
            enforce_api_response_limit(&state.app, response, head_only)
        }
        ApiOutcome::NotFound => {
            if let Some(static_files) = &state.static_files {
                let response = static_files.handle(&parts.method, parts.uri.path());
                let mut response =
                    enforce_static_response_limit(&state.app, response, head_only);
                apply_cors_headers(&state.app, &mut response);
                response
            } else {
                finalize_error_response(
                    &state.app,
                    ApiError::not_found(ROUTE_NOT_FOUND_MESSAGE),
                    head_only,
                )
            }
        }
    }
}

fn request_headers_too_large(headers: &HeaderMap) -> bool {
    let mut total = 0usize;
    for (name, value) in headers {
        let line_size = name
            .as_str()
            .len()
            .saturating_add(value.as_bytes().len())
            .saturating_add(4);
        total = total.saturating_add(line_size);
        if total > MAX_REQUEST_HEADER_BYTES {
            return true;
        }
    }
    false
}

async fn collect_request_body(
    headers: &HeaderMap,
    mut body: Incoming,
) -> Result<Bytes, BodyError> {
    if headers.contains_key(CONTENT_LENGTH) && headers.contains_key(TRANSFER_ENCODING) {
        return Err(BodyError::Malformed);
    }

    validate_content_encoding(headers)?;
    validate_transfer_encoding(headers)?;

    let declared = declared_content_length(headers)?;
    if let Some(length) = declared {
        if length > MAX_REQUEST_BODY_BYTES as u64 {
            return Err(BodyError::TooLarge);
        }
    }

    let capacity = declared.unwrap_or(0) as usize;
    let mut data = BytesMut::with_capacity(capacity);

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| BodyError::Malformed)?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };

        if data.len().saturating_add(chunk.len()) > MAX_REQUEST_BODY_BYTES {
            return Err(BodyError::TooLarge);
        }
        data.extend_from_slice(&chunk);
    }

    if let Some(length) = declared {
        if data.len() as u64 != length {
            return Err(BodyError::Malformed);
        }
    }

    Ok(data.freeze())
}

fn validate_content_encoding(headers: &HeaderMap) -> Result<(), BodyError> {
    for value in headers.get_all(CONTENT_ENCODING).iter() {
        let text = value.to_str().map_err(|_| BodyError::Malformed)?;
        for token in text.split(',') {
            let token = token.trim();
            if token.is_empty() || !token.eq_ignore_ascii_case("identity") {
                return Err(BodyError::Malformed);
            }
        }
    }
    Ok(())
}

fn validate_transfer_encoding(headers: &HeaderMap) -> Result<(), BodyError> {
    let mut saw_chunked = false;
    for value in headers.get_all(TRANSFER_ENCODING).iter() {
        let text = value.to_str().map_err(|_| BodyError::Malformed)?;
        for token in text.split(',') {
            let token = token.trim();
            if token.is_empty() || !token.eq_ignore_ascii_case("chunked") || saw_chunked {
                return Err(BodyError::Malformed);
            }
            saw_chunked = true;
        }
    }
    Ok(())
}

fn declared_content_length(headers: &HeaderMap) -> Result<Option<u64>, BodyError> {
    let mut values = headers.get_all(CONTENT_LENGTH).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(BodyError::Malformed);
    }

    let text = value.to_str().map_err(|_| BodyError::Malformed)?;
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return Err(BodyError::Malformed);
    }

    let mut length = 0u64;
    for &byte in bytes {
        length = length
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'));
        if length > MAX_REQUEST_BODY_BYTES as u64 {
            return Err(BodyError::TooLarge);
        }
    }

    Ok(Some(length))
}

#[derive(Debug, Clone, Copy)]
enum BodyError {
    TooLarge,
    Malformed,
}

impl BodyError {
    const fn into_api_error(self) -> ApiError {
        match self {
            Self::TooLarge => ApiError::body_too_large(BODY_TOO_LARGE_MESSAGE),
            Self::Malformed => ApiError::bad_request(BODY_MALFORMED_MESSAGE),
        }
    }
}

fn enforce_api_response_limit(
    state: &AppState,
    response: Response<Full<Bytes>>,
    head_only: bool,
) -> Response<Full<Bytes>> {
    let too_large = response_content_length(&response)
        .is_some_and(|length| length > MAX_RESPONSE_JSON_BYTES as u64);
    if too_large {
        finalize_error_response(
            state,
            ApiError::response_too_large(RESPONSE_TOO_LARGE_MESSAGE),
            head_only,
        )
    } else {
        response
    }
}

fn enforce_static_response_limit(
    state: &AppState,
    response: Response<Full<Bytes>>,
    head_only: bool,
) -> Response<Full<Bytes>> {
    let too_large =
        response_content_length(&response).is_some_and(|length| length > MAX_STATIC_FILE_SIZE);
    if too_large {
        finalize_error_response(
            state,
            ApiError::body_too_large(STATIC_TOO_LARGE_MESSAGE),
            head_only,
        )
    } else {
        response
    }
}

fn response_content_length(response: &Response<Full<Bytes>>) -> Option<u64> {
    let value = response.headers().get(CONTENT_LENGTH)?;
    value.to_str().ok()?.parse().ok()
}

fn force_close(mut response: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
