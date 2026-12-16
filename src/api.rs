use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{Method, Response, StatusCode, Uri};
use serde_json::Value;

use crate::db::{record_id, Collection, DbSnapshot, Record};
use crate::error::{ApiError, JSON_CONTENT_TYPE};
use crate::id::{decode_path_segment, parse_decoded_path_segment, ResourceId};
use crate::json;
use crate::query::{Query, QueryResponse};
use crate::state::AppState;

pub const MAX_REQUEST_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RESPONSE_JSON_BYTES: usize = 8 * 1024 * 1024;

const INVALID_PATH_MESSAGE: &str = "Invalid request path";
const INVALID_RESOURCE_ID_MESSAGE: &str = "Invalid resource id in request path";
const INVALID_BODY_MESSAGE: &str = "Request body must be a JSON object";
const REQUEST_BODY_TOO_LARGE_MESSAGE: &str = "Request body exceeds the 8 MiB limit";
const RESPONSE_TOO_LARGE_MESSAGE: &str = "Response body exceeds the 8 MiB limit";
const READ_ONLY_MESSAGE: &str = "Database is read-only";
const METHOD_NOT_ALLOWED_MESSAGE: &str = "Method not allowed";
const SINGLETON_WRITE_MESSAGE: &str = "Singleton resources do not support writes";
const COLLECTION_NOT_FOUND_MESSAGE: &str = "Collection not found";
const RESOURCE_NOT_FOUND_MESSAGE: &str = "Resource not found";
const ROUTE_NOT_FOUND_MESSAGE: &str = "Route not found";
const CREATED_ID_MISSING_MESSAGE: &str = "Created resource is missing an id";
const INVALID_RESPONSE_HEADER_MESSAGE: &str =
    "Request URI cannot be represented in response headers";

#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: Method,
    pub uri: Uri,
    pub body: Bytes,
}

impl ApiRequest {
    pub fn new(method: Method, uri: Uri, body: Bytes) -> Self {
        Self { method, uri, body }
    }
}

pub enum ApiOutcome {
    Handled(Response<Full<Bytes>>),
    NotFound,
}

pub fn handle_request(state: &AppState, request: ApiRequest) -> ApiOutcome {
    let ApiRequest { method, uri, body } = request;
    handle_api(state, &method, &uri, body)
}

pub fn handle_api(state: &AppState, method: &Method, uri: &Uri, body: Bytes) -> ApiOutcome {
    let is_head = *method == Method::HEAD;
    let snapshot = state.snapshot();

    if body.len() > MAX_REQUEST_BODY_BYTES {
        return finish_result(
            state,
            Err(ApiError::body_too_large(REQUEST_BODY_TOO_LARGE_MESSAGE)),
            is_head,
        );
    }

    if *method == Method::OPTIONS {
        return ApiOutcome::Handled(options_response(state));
    }

    let raw_path = uri.path();
    let raw_query = uri.query().unwrap_or("");

    let base_segments = match parse_path_segments(raw_path) {
        Ok(segments) => segments,
        Err(error) => return finish_result(state, Err(error), is_head),
    };

    let custom_target = state.routes().resolve_segments(&base_segments);
    let (segments, custom_matched) = match custom_target {
        Some(target) => match parse_path_segments(&target) {
            Ok(segments) => (segments, true),
            Err(error) => return finish_result(state, Err(error), is_head),
        },
        None => (base_segments, false),
    };

    let route = match resolve_native_route(&snapshot, &segments) {
        Ok(Some(route)) => route,
        Ok(None) => {
            if custom_matched {
                return finish_result(
                    state,
                    Err(ApiError::not_found(ROUTE_NOT_FOUND_MESSAGE)),
                    is_head,
                );
            }
            return ApiOutcome::NotFound;
        }
        Err(error) => return finish_result(state, Err(error), is_head),
    };

    let result = dispatch_route(
        state,
        &snapshot,
        route,
        method,
        raw_path,
        raw_query,
        &body,
    );
    finish_result(state, result, is_head)
}

pub fn options_response(state: &AppState) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    apply_cors_headers(state, &mut response);
    response
}

pub fn finalize_error_response(
    state: &AppState,
    error: ApiError,
    head_only: bool,
) -> Response<Full<Bytes>> {
    let mut response = error.into_response();
    apply_cors_headers(state, &mut response);
    if head_only {
        strip_response_body(response)
    } else {
        response
    }
}

pub fn apply_cors_headers(state: &AppState, response: &mut Response<Full<Bytes>>) {
    if !state.config().cors_enabled() {
        return;
    }

    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("access-control-allow-origin"),
        HeaderValue::from_static("*"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-methods"),
        HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-headers"),
        HeaderValue::from_static("Content-Type, Accept"),
    );
}

pub fn strip_response_body(
    mut response: Response<Full<Bytes>>,
) -> Response<Full<Bytes>> {
    *response.body_mut() = Full::new(Bytes::new());
    response
}

fn finish_result(
    state: &AppState,
    result: Result<Response<Full<Bytes>>, ApiError>,
    head_only: bool,
) -> ApiOutcome {
    match result {
        Ok(mut response) => {
            apply_cors_headers(state, &mut response);
            if head_only {
                response = strip_response_body(response);
            }
            ApiOutcome::Handled(response)
        }
        Err(error) => ApiOutcome::Handled(finalize_error_response(
            state, error, head_only,
        )),
    }
}

fn parse_path_segments(raw_path: &str) -> Result<Vec<String>, ApiError> {
    if raw_path.is_empty() {
        return Ok(Vec::new());
    }

    if !raw_path.starts_with('/') {
        return Err(ApiError::bad_request(INVALID_PATH_MESSAGE));
    }

    let mut segments = Vec::new();
    for raw_segment in raw_path[1..].split('/') {
        if raw_segment.is_empty() {
            continue;
        }

        let decoded = decode_path_segment(raw_segment)
            .map_err(|_| ApiError::bad_request(INVALID_PATH_MESSAGE))?;
        segments.push(decoded);
    }

    Ok(segments)
}

enum NativeRoute {
    Collection(String),
    Item(String, ResourceId),
}

fn resolve_native_route(
    snapshot: &DbSnapshot,
    segments: &[String],
) -> Result<Option<NativeRoute>, ApiError> {
    match segments {
        [] => Ok(None),
        [collection] => {
            if snapshot.contains_collection(collection) {
                Ok(Some(NativeRoute::Collection(collection.to_owned())))
            } else {
                Ok(None)
            }
        }
        [collection, raw_id] => {
            let Some(value) = snapshot.collection(collection) else {
                return Ok(None);
            };
            if value.as_array().is_none() {
                return Ok(None);
            }

            let id = parse_decoded_path_segment(raw_id.as_str())
                .map_err(|_| ApiError::bad_request(INVALID_PATH_MESSAGE))?
                .ok_or_else(|| {
                    ApiError::bad_request(INVALID_RESOURCE_ID_MESSAGE)
                })?;

            Ok(Some(NativeRoute::Item(collection.to_owned(), id)))
        }
        _ => Ok(None),
    }
}

fn dispatch_route(
    state: &AppState,
    snapshot: &DbSnapshot,
    route: NativeRoute,
    method: &Method,
    raw_path: &str,
    raw_query: &str,
    body: &Bytes,
) -> Result<Response<Full<Bytes>>, ApiError> {
    match route {
        NativeRoute::Collection(collection_name) => dispatch_collection(
            state,
            snapshot,
            &collection_name,
            method,
            raw_path,
            raw_query,
            body,
        ),
        NativeRoute::Item(collection_name, id) => dispatch_item(
            state,
            snapshot,
            &collection_name,
            &id,
            method,
            raw_query,
            body,
        ),
    }
}

fn dispatch_collection(
    state: &AppState,
    snapshot: &DbSnapshot,
    collection_name: &str,
    method: &Method,
    raw_path: &str,
    raw_query: &str,
    body: &Bytes,
) -> Result<Response<Full<Bytes>>, ApiError> {
    let collection = snapshot
        .collection(collection_name)
        .ok_or_else(|| ApiError::not_found(COLLECTION_NOT_FOUND_MESSAGE))?;

    match collection {
        Collection::Array(_) => {
            if is_get_method(method) {
                let query = Query::parse(raw_query)?;
                let response_data =
                    query.execute_collection(snapshot, collection_name, raw_path)?;
                build_query_response(response_data)
            } else if *method == Method::POST {
                if state.config().read_only() {
                    return Err(ApiError::method_not_allowed(READ_ONLY_MESSAGE));
                }

                let record = parse_json_object(body)?;
                let created = state.create_record(collection_name, record)?;
                build_created_response(collection_name, created)
            } else {
                Err(ApiError::method_not_allowed(METHOD_NOT_ALLOWED_MESSAGE))
            }
        }
        Collection::Singleton(record) => {
            if is_get_method(method) {
                let query = Query::parse(raw_query)?;
                query.validate_item_query()?;
                let value = Value::Object(record.clone());
                build_json_response(StatusCode::OK, &value)
            } else {
                Err(ApiError::method_not_allowed(SINGLETON_WRITE_MESSAGE))
            }
        }
    }
}

fn dispatch_item(
    state: &AppState,
    snapshot: &DbSnapshot,
    collection_name: &str,
    id: &ResourceId,
    method: &Method,
    raw_query: &str,
    body: &Bytes,
) -> Result<Response<Full<Bytes>>, ApiError> {
    if is_get_method(method) {
        let query = Query::parse(raw_query)?;
        query.validate_item_query()?;
        let record = snapshot
            .get_record(collection_name, id)
            .ok_or_else(|| ApiError::not_found(RESOURCE_NOT_FOUND_MESSAGE))?;
        let value = Value::Object(record.clone());
        return build_json_response(StatusCode::OK, &value);
    }

    if *method == Method::POST {
        return Err(ApiError::method_not_allowed(METHOD_NOT_ALLOWED_MESSAGE));
    }

    if *method == Method::PUT {
        ensure_writable(state)?;
        let replacement = parse_json_object(body)?;
        let record = state.replace_record(collection_name, id, replacement)?;
        return build_record_response(record);
    }

    if *method == Method::PATCH {
        ensure_writable(state)?;
        let patch = parse_json_object(body)?;
        let record = state.patch_record(collection_name, id, patch)?;
        return build_record_response(record);
    }

    if *method == Method::DELETE {
        ensure_writable(state)?;
        let deleted = state.delete_record(collection_name, id)?;
        return build_record_response(deleted);
    }

    Err(ApiError::method_not_allowed(METHOD_NOT_ALLOWED_MESSAGE))
}

fn is_get_method(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD
}

fn ensure_writable(state: &AppState) -> Result<(), ApiError> {
    if state.config().read_only() {
        Err(ApiError::method_not_allowed(READ_ONLY_MESSAGE))
    } else {
        Ok(())
    }
}

fn parse_json_object(body: &Bytes) -> Result<Record, ApiError> {
    let value = json::parse_slice(body.as_ref())
        .map_err(|_| ApiError::bad_request(INVALID_BODY_MESSAGE))?;

    match value {
        Value::Object(object) => Ok(object),
        _ => Err(ApiError::bad_request(INVALID_BODY_MESSAGE)),
    }
}

fn build_query_response(
    response_data: QueryResponse,
) -> Result<Response<Full<Bytes>>, ApiError> {
    let QueryResponse {
        records,
        total_count,
        link,
    } = response_data;

    let values: Vec<Value> = records.into_iter().map(Value::Object).collect();
    let value = Value::Array(values);
    let mut response = build_json_response(StatusCode::OK, &value)?;
    attach_query_metadata(&mut response, total_count, link)?;
    Ok(response)
}

fn build_created_response(
    collection_name: &str,
    created: Record,
) -> Result<Response<Full<Bytes>>, ApiError> {
    let id = record_id(&created)
        .ok_or_else(|| ApiError::bad_request(CREATED_ID_MISSING_MESSAGE))?;
    let encoded_id = id.to_path_segment();
    let location = format!("/{collection_name}/{encoded_id}");
    let location_value = HeaderValue::from_str(&location)
        .map_err(|_| ApiError::bad_request(INVALID_RESPONSE_HEADER_MESSAGE))?;

    let value = Value::Object(created);
    let mut response = build_json_response(StatusCode::CREATED, &value)?;
    response
        .headers_mut()
        .insert(HeaderName::from_static("location"), location_value);
    Ok(response)
}

fn build_record_response(record: Record) -> Result<Response<Full<Bytes>>, ApiError> {
    let value = Value::Object(record);
    build_json_response(StatusCode::OK, &value)
}

fn build_json_response(
    status: StatusCode,
    value: &Value,
) -> Result<Response<Full<Bytes>>, ApiError> {
    let encoded = serde_json::to_vec(value)
        .map_err(|_| ApiError::response_too_large(RESPONSE_TOO_LARGE_MESSAGE))?;

    if encoded.len() > MAX_RESPONSE_JSON_BYTES {
        return Err(ApiError::response_too_large(
            RESPONSE_TOO_LARGE_MESSAGE,
        ));
    }

    let length = encoded.len();
    let mut response = Response::new(Full::new(Bytes::from(encoded)));
    *response.status_mut() = status;

    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(JSON_CONTENT_TYPE),
    );
    headers.insert(
        CONTENT_LENGTH,
        content_length_header(length),
    );

    Ok(response)
}

fn attach_query_metadata(
    response: &mut Response<Full<Bytes>>,
    total_count: Option<usize>,
    link: Option<String>,
) -> Result<(), ApiError> {
    if let Some(total) = total_count {
        let value = HeaderValue::from_str(&total.to_string())
            .map_err(|_| ApiError::bad_request(INVALID_RESPONSE_HEADER_MESSAGE))?;
        response.headers_mut().insert(
            HeaderName::from_static("x-total-count"),
            value,
        );
    }

    if let Some(link) = link {
        let value = HeaderValue::from_str(&link)
            .map_err(|_| ApiError::bad_request(INVALID_RESPONSE_HEADER_MESSAGE))?;
        response
            .headers_mut()
            .insert(HeaderName::from_static("link"), value);
    }

    Ok(())
}

fn content_length_header(length: usize) -> HeaderValue {
    HeaderValue::from_str(&length.to_string())
        .expect("decimal response length is a valid header value")
}
