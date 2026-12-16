use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Response, StatusCode};

use crate::error::ApiError;

pub const MAX_STATIC_FILE_SIZE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct StaticFiles {
    root: Option<PathBuf>,
}

impl StaticFiles {
    pub fn new(directory: impl AsRef<Path>) -> Self {
        Self {
            root: resolve_root(directory.as_ref()),
        }
    }

    pub fn handle(&self, method: &Method, raw_path: &str) -> Response<Full<Bytes>> {
        let is_head = method == &Method::HEAD;
        match self.try_handle(method, raw_path) {
            Ok(response) => response,
            Err(error) => {
                let mut response = error.into_response();
                if is_head {
                    *response.body_mut() = Full::new(Bytes::new());
                }
                response
            }
        }
    }

    fn try_handle(
        &self,
        method: &Method,
        raw_path: &str,
    ) -> Result<Response<Full<Bytes>>, ApiError> {
        if method == &Method::OPTIONS {
            return Ok(no_content_response());
        }

        let target = self.resolve_target(raw_path)?;

        if method == &Method::GET {
            serve_file(&target, false)
        } else if method == &Method::HEAD {
            serve_file(&target, true)
        } else {
            Err(ApiError::method_not_allowed("Method not allowed"))
        }
    }

    fn resolve_target(&self, raw_path: &str) -> Result<PathBuf, ApiError> {
        let root = self.root.as_deref().ok_or_else(static_not_found)?;
        let segments = parse_static_segments(raw_path)?;
        let mut candidate = root.to_path_buf();

        if let Some((last, parents)) = segments.split_last() {
            for segment in parents {
                candidate.push(segment.as_str());
                let metadata =
                    fs::symlink_metadata(&candidate).map_err(|_| static_not_found())?;
                let file_type = metadata.file_type();
                if file_type.is_symlink() || !file_type.is_dir() {
                    return Err(static_not_found());
                }
            }

            candidate.push(last.as_str());
            let metadata =
                fs::symlink_metadata(&candidate).map_err(|_| static_not_found())?;
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Err(static_not_found());
            }
            if file_type.is_dir() {
                candidate.push("index.html");
                regular_file_metadata(&candidate)?;
            } else if !file_type.is_file() {
                return Err(static_not_found());
            }
        } else {
            candidate.push("index.html");
            regular_file_metadata(&candidate)?;
        }

        let canonical = fs::canonicalize(&candidate).map_err(|_| static_not_found())?;
        if !canonical.starts_with(root) {
            return Err(static_not_found());
        }

        regular_file_metadata(&canonical)?;
        Ok(canonical)
    }
}

fn serve_file(path: &Path, head: bool) -> Result<Response<Full<Bytes>>, ApiError> {
    let file = File::open(path).map_err(|_| static_not_found())?;
    let metadata = file.metadata().map_err(|_| static_not_found())?;
    if !metadata.is_file() {
        return Err(static_not_found());
    }
    if metadata.len() > MAX_STATIC_FILE_SIZE {
        return Err(static_too_large());
    }

    let content_type = mime_type_for_path(path);
    if head {
        return Ok(build_static_response(
            Bytes::new(),
            metadata.len(),
            &content_type,
        ));
    }

    let capacity = usize::try_from(metadata.len()).unwrap_or(0);
    let mut contents = Vec::with_capacity(capacity);
    let mut limited = file.take(MAX_STATIC_FILE_SIZE + 1);
    limited
        .read_to_end(&mut contents)
        .map_err(|_| static_not_found())?;

    if contents.len() as u64 > MAX_STATIC_FILE_SIZE {
        return Err(static_too_large());
    }

    let content_length = contents.len() as u64;
    Ok(build_static_response(
        Bytes::from(contents),
        content_length,
        &content_type,
    ))
}

fn build_static_response(
    body: Bytes,
    content_length: u64,
    content_type: &str,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    let content_type_value = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    headers.insert(CONTENT_TYPE, content_type_value);
    headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&content_length.to_string())
            .expect("decimal content length is a valid header value"),
    );
    response
}

fn no_content_response() -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

fn mime_type_for_path(path: &Path) -> String {
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return "application/octet-stream".to_owned();
    };
    let extension = extension.to_ascii_lowercase();
    let supported = matches!(
        extension.as_str(),
        "html"
            | "css"
            | "js"
            | "json"
            | "txt"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "ico"
            | "wasm"
    );
    if !supported {
        return "application/octet-stream".to_owned();
    }

    mime_guess::from_ext(&extension)
        .first_or_octet_stream()
        .to_string()
}

fn resolve_root(directory: &Path) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(directory).ok()?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return None;
    }

    let canonical = fs::canonicalize(directory).ok()?;
    if !fs::metadata(&canonical).ok()?.is_dir() {
        return None;
    }
    Some(canonical)
}

fn regular_file_metadata(path: &Path) -> Result<Metadata, ApiError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| static_not_found())?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_file() {
        return Err(static_not_found());
    }
    Ok(metadata)
}

fn parse_static_segments(raw_path: &str) -> Result<Vec<String>, ApiError> {
    let path_only = raw_path
        .split_once('?')
        .map_or(raw_path, |(path, _)| path);
    let path_only = path_only
        .split_once('#')
        .map_or(path_only, |(path, _)| path);
    let decoded = percent_decode_utf8(path_only)?;

    if !decoded.starts_with('/') || decoded.contains('\\') || decoded.contains('\0') {
        return Err(static_not_found());
    }

    let mut segments = Vec::new();
    for segment in decoded.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || !is_safe_segment(segment) {
            return Err(static_not_found());
        }
        segments.push(segment.to_owned());
    }
    Ok(segments)
}

fn is_safe_segment(segment: &str) -> bool {
    let mut components = Path::new(segment).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn percent_decode_utf8(input: &str) -> Result<String, ApiError> {
    let input_bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(input_bytes.len());
    let mut index = 0;

    while index < input_bytes.len() {
        if input_bytes[index] == b'%' {
            let high = input_bytes
                .get(index + 1)
                .copied()
                .and_then(hex_value)
                .ok_or_else(static_not_found)?;
            let low = input_bytes
                .get(index + 2)
                .copied()
                .and_then(hex_value)
                .ok_or_else(static_not_found)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(input_bytes[index]);
            index += 1;
        }
    }

    String::from_utf8(decoded).map_err(|_| static_not_found())
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn static_not_found() -> ApiError {
    ApiError::not_found("Static file not found")
}

fn static_too_large() -> ApiError {
    ApiError::body_too_large("Static file too large")
}
