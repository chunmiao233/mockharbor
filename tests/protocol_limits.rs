mod common;

use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use common::{
    HttpResponse, TestServer, fixture_db_path, start_server, start_server_with_args, temp_dir,
    write_temp_file,
};

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MIN_DELAYED_ELAPSED: Duration = Duration::from_millis(90);
const MAX_CONNECTIONS: usize = 100;

fn assert_content_length_matches_body(response: &HttpResponse) {
    let content_length = response
        .header("Content-Length")
        .expect("response must include Content-Length");
    let content_length: usize = content_length
        .parse()
        .expect("Content-Length must be a decimal integer");
    assert_eq!(content_length, response.body.len());
}

fn assert_error_response(response: &HttpResponse, expected_status: u16, expected_code: &str) {
    assert_eq!(
        response.status,
        expected_status,
        "unexpected body: {}",
        response.body_lossy()
    );
    assert_content_length_matches_body(response);

    let content_type = response.header("Content-Type");
    assert_eq!(content_type, Some("application/json; charset=utf-8"));

    let body: serde_json::Value = response.json().expect("error response must be valid JSON");
    let object = body
        .as_object()
        .expect("error response must be a JSON object");
    assert_eq!(object.len(), 2, "unexpected error object fields");

    let error_code = object.get("error").and_then(serde_json::Value::as_str);
    assert_eq!(error_code, Some(expected_code));

    let message = object
        .get("message")
        .and_then(serde_json::Value::as_str)
        .expect("error response must include a string message");
    assert!(!message.is_empty(), "error message must not be empty");
}

fn assert_delayed(elapsed: Duration, label: &str) {
    assert!(
        elapsed >= MIN_DELAYED_ELAPSED,
        "{label} response completed after {elapsed:?}"
    );
}

fn assert_default_cors(response: &HttpResponse) {
    let origin = response.header("Access-Control-Allow-Origin");
    assert_eq!(origin, Some("*"));

    let methods = response.header("Access-Control-Allow-Methods");
    let expected_methods = Some("GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS");
    assert_eq!(methods, expected_methods);

    let headers = response.header("Access-Control-Allow-Headers");
    assert_eq!(headers, Some("Content-Type, Accept"));

    let credentials = response.header("Access-Control-Allow-Credentials");
    assert!(credentials.is_none());
}

fn assert_no_cors(response: &HttpResponse) {
    for (name, value) in &response.headers {
        let lowercase = name.to_ascii_lowercase();
        assert!(
            !lowercase.starts_with("access-control-"),
            "unexpected CORS header {name}: {value}"
        );
    }
}

fn timed_request(
    server: &TestServer,
    method: &str,
    target: &str,
) -> (HttpResponse, Duration) {
    let started = Instant::now();
    let response = server
        .request(method, target, &[], &[])
        .expect("timed request failed");
    (response, started.elapsed())
}

fn begin_request(request: &mut Vec<u8>, method: &str, target: &str, addr: SocketAddr) {
    let line = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n");
    request.extend_from_slice(line.as_bytes());
}

fn build_chunked_post(addr: SocketAddr, target: &str, chunks: &[&[u8]]) -> Vec<u8> {
    let mut request = Vec::new();
    begin_request(&mut request, "POST", target, addr);
    request.extend_from_slice(b"Content-Type: application/json\r\n");
    request.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    request.extend_from_slice(b"Connection: close\r\n\r\n");

    for chunk in chunks {
        let size = format!("{:x}\r\n", chunk.len());
        request.extend_from_slice(size.as_bytes());
        request.extend_from_slice(chunk);
        request.extend_from_slice(b"\r\n");
    }

    request.extend_from_slice(b"0\r\n\r\n");
    request
}

fn oversized_json_object() -> Vec<u8> {
    let mut body = Vec::with_capacity(MAX_BODY_BYTES + 32);
    body.extend_from_slice(b"{\"padding\":\"");
    body.resize(MAX_BODY_BYTES, b'a');
    body.extend_from_slice(b"\"}");
    body
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let len = u16::try_from(data.len()).expect("gzip payload too large");
    let header: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff];

    let mut output = Vec::new();
    output.extend_from_slice(&header);
    output.push(0x01);
    output.extend_from_slice(&len.to_le_bytes());
    output.extend_from_slice(&(!len).to_le_bytes());
    output.extend_from_slice(data);
    output.extend_from_slice(&crc32(data).to_le_bytes());
    output.extend_from_slice(&(data.len() as u32).to_le_bytes());
    output
}

fn timed_out_error(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::TimedOut, message)
}

fn assert_no_response_within(stream: &mut TcpStream, duration: Duration) -> io::Result<()> {
    let deadline = Instant::now() + duration;
    let mut buffer = [0_u8; 64];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        stream.set_read_timeout(Some(remaining))?;

        match stream.read(&mut buffer) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "connection closed before the request line was complete",
                ));
            }
            Ok(read) => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("received {read} bytes before the request line was complete"),
                ));
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                if Instant::now() >= deadline {
                    return Ok(());
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn read_to_eof_with_timeout(
    stream: &mut TcpStream,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut data = Vec::new();
    let mut buffer = [0_u8; 4096];

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out_error("timed out reading response body"));
        }
        stream.set_read_timeout(Some(remaining))?;

        match stream.read(&mut buffer) {
            Ok(0) => return Ok(data),
            Ok(read) => data.extend_from_slice(&buffer[..read]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                return Err(timed_out_error("timed out reading response body"));
            }
            Err(err) => return Err(err),
        }
    }
}

fn read_response_head(stream: &mut TcpStream, timeout: Duration) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut data = Vec::new();
    let mut buffer = [0_u8; 2048];

    loop {
        if data.windows(4).any(|window| window == &b"\r\n\r\n"[..]) {
            return Ok(data);
        }
        if data.len() > 64 * 1024 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "response headers exceeded test client limit",
            ));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out_error("timed out reading response headers"));
        }
        stream.set_read_timeout(Some(remaining))?;

        match stream.read(&mut buffer) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "connection closed before response headers",
                ));
            }
            Ok(read) => data.extend_from_slice(&buffer[..read]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                return Err(timed_out_error("timed out reading response headers"));
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_connection_closed_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof
            | ErrorKind::WriteZero
    )
}

#[test]
fn delay_covers_api_static_options_and_error_responses() {
    let static_dir = temp_dir();
    write_temp_file(static_dir.path(), "asset.txt", b"static-delay-body")
        .expect("failed to write static file");
    let static_arg = static_dir.path().to_string_lossy().into_owned();

    let server = start_server_with_args(
        fixture_db_path(),
        vec![
            "--delay".to_owned(),
            "100".to_owned(),
            "--static".to_owned(),
            static_arg,
        ],
    )
    .expect("start failed");

    let (api_response, api_elapsed) = timed_request(&server, "GET", "/posts");
    assert_eq!(api_response.status, 200);
    assert_content_length_matches_body(&api_response);
    assert_delayed(api_elapsed, "API");

    let (static_response, static_elapsed) = timed_request(&server, "GET", "/asset.txt");
    assert_eq!(static_response.status, 200);
    assert_eq!(
        static_response.body.as_slice(),
        b"static-delay-body"
    );
    assert_content_length_matches_body(&static_response);
    assert_delayed(static_elapsed, "static");

    let (options_response, options_elapsed) = timed_request(&server, "OPTIONS", "/posts");
    assert_eq!(options_response.status, 204);
    assert!(options_response.body.is_empty());
    assert_delayed(options_elapsed, "OPTIONS");

    let (error_response, error_elapsed) = timed_request(&server, "GET", "/missing-route");
    assert_error_response(&error_response, 404, "not_found");
    assert_delayed(error_elapsed, "error");

    let addr = server.addr();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .expect("connect failed");
    stream
        .write_all(b"GET /po")
        .expect("failed to write partial request line");
    assert_no_response_within(&mut stream, Duration::from_millis(250))
        .expect("unexpected early response");

    let completion = format!("sts HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    let completion_started = Instant::now();
    stream.write_all(completion.as_bytes()).expect("write");
    let response_bytes = read_to_eof_with_timeout(&mut stream, Duration::from_secs(5))
        .expect("read failed");
    let completion_elapsed = completion_started.elapsed();

    assert!(
        response_bytes.starts_with(b"HTTP/1.1 200"),
        "unexpected response: {}",
        String::from_utf8_lossy(&response_bytes)
    );
    assert_delayed(completion_elapsed, "completed request line");
}

#[test]
fn cors_default_and_no_cors_switches() {
    let server = start_server(fixture_db_path()).expect("start failed");

    let origin_headers = [("Origin", "https://example.invalid")];
    let get = server
        .request("GET", "/posts", &origin_headers, &[])
        .expect("GET failed");
    assert_eq!(get.status, 200);
    assert_content_length_matches_body(&get);
    assert_default_cors(&get);

    let options = server.options("/posts").expect("OPTIONS failed");
    assert_eq!(options.status, 204);
    assert!(options.body.is_empty());
    assert_default_cors(&options);

    let missing = server
        .get("/does-not-exist")
        .expect("GET failed");
    assert_error_response(&missing, 404, "not_found");
    assert_default_cors(&missing);

    let no_cors = start_server_with_args(fixture_db_path(), ["--no-cors"])
        .expect("start failed");

    let get_without_cors = no_cors.get("/posts").expect("GET failed");
    assert_eq!(get_without_cors.status, 200);
    assert_content_length_matches_body(&get_without_cors);
    assert_no_cors(&get_without_cors);

    let options_without_cors = no_cors.options("/posts").expect("OPTIONS failed");
    assert_eq!(options_without_cors.status, 204);
    assert!(options_without_cors.body.is_empty());
    assert_no_cors(&options_without_cors);

    let missing_without_cors = no_cors
        .get("/does-not-exist")
        .expect("GET failed");
    assert_error_response(&missing_without_cors, 404, "not_found");
    assert_no_cors(&missing_without_cors);
}

#[test]
fn options_and_head_match_get_semantics() {
    let server = start_server(fixture_db_path()).expect("start failed");

    let options = server.options("/posts").expect("OPTIONS failed");
    assert_eq!(options.status, 204);
    assert!(options.body.is_empty());

    for target in ["/posts", "/posts/1"] {
        let get = server.get(target).expect("GET failed");
        assert_eq!(get.status, 200);
        assert_content_length_matches_body(&get);

        let head = server.head(target).expect("HEAD failed");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header("Content-Type"),
            get.header("Content-Type")
        );
        assert_eq!(
            head.header("Content-Length"),
            get.header("Content-Length")
        );
    }

    let missing_get = server
        .get("/posts/999999999")
        .expect("GET failed");
    assert_error_response(&missing_get, 404, "not_found");

    let missing_head = server
        .head("/posts/999999999")
        .expect("HEAD failed");
    assert_eq!(missing_head.status, 404);
    assert!(missing_head.body.is_empty());
    assert_eq!(
        missing_head.header("Content-Type"),
        missing_get.header("Content-Type")
    );
    assert_eq!(
        missing_head.header("Content-Length"),
        missing_get.header("Content-Length")
    );
}

#[test]
fn chunked_requests_work_and_compression_is_not_enabled() {
    let server = start_server(fixture_db_path()).expect("start failed");

    let chunks: [&[u8]; 2] = [b"{\"title\":", b"\"chunked-created\"}"];
    let raw = build_chunked_post(server.addr(), "/posts", &chunks);
    let created = server.raw(&raw).expect("chunked POST failed");
    assert_eq!(
        created.status,
        201,
        "unexpected body: {}",
        created.body_lossy()
    );
    assert_content_length_matches_body(&created);

    let created_json = created.json().expect("created response must be JSON");
    assert_eq!(created_json["title"], "chunked-created");
    assert!(created_json.get("id").is_some());

    let accept_headers = [("Accept-Encoding", "gzip, br")];
    let accept_encoding = server
        .request("GET", "/posts", &accept_headers, &[])
        .expect("GET failed");
    assert_eq!(accept_encoding.status, 200);
    assert!(accept_encoding.header("Content-Encoding").is_none());
    assert!(accept_encoding.header("Transfer-Encoding").is_none());
    assert_eq!(
        accept_encoding.header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_content_length_matches_body(&accept_encoding);
    accept_encoding.json().expect("response must be valid JSON");

    let payload = br#"{"title":"compressed"}"#;
    let gzip_body = gzip_stored(payload);
    let compressed_headers = [
        ("Content-Type", "application/json"),
        ("Content-Encoding", "gzip"),
    ];
    let compressed = server
        .post("/posts", &compressed_headers, &gzip_body)
        .expect("compressed POST failed");
    assert_error_response(&compressed, 400, "bad_request");
}

#[test]
fn content_length_mismatch_and_bad_chunks_are_bad_requests() {
    let server = start_server(fixture_db_path()).expect("start failed");
    let addr = server.addr();

    let short_body = br#"{"title":"short"}"#;
    let declared = short_body.len() + 10;
    let mut raw = Vec::new();
    begin_request(&mut raw, "POST", "/posts", addr);
    raw.extend_from_slice(b"Content-Type: application/json\r\n");
    raw.extend_from_slice(format!("Content-Length: {declared}\r\n").as_bytes());
    raw.extend_from_slice(b"Connection: close\r\n\r\n");
    raw.extend_from_slice(short_body);

    let response = server.raw(&raw).expect("request failed");
    assert_error_response(&response, 400, "bad_request");

    let mut malformed_chunked = Vec::new();
    begin_request(&mut malformed_chunked, "POST", "/posts", addr);
    malformed_chunked.extend_from_slice(b"Content-Type: application/json\r\n");
    malformed_chunked.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    malformed_chunked.extend_from_slice(b"Connection: close\r\n\r\n");
    malformed_chunked.extend_from_slice(b"not-hex\r\n");
    malformed_chunked.extend_from_slice(b"{\"title\":\"bad\"}\r\n0\r\n\r\n");

    let malformed_response = server
        .raw(&malformed_chunked)
        .expect("request failed");
    assert_error_response(&malformed_response, 400, "bad_request");
}

#[test]
fn request_headers_over_limit_return_431() {
    let server = start_server(fixture_db_path()).expect("start failed");
    let addr = server.addr();

    let mut raw = Vec::new();
    begin_request(&mut raw, "GET", "/posts", addr);
    raw.extend_from_slice(b"X-Fill: ");
    let fill_len = MAX_HEADER_BYTES + 4 * 1024;
    raw.resize(raw.len() + fill_len, b'a');
    raw.extend_from_slice(b"\r\nConnection: close\r\n\r\n");

    let response = server
        .raw(&raw)
        .expect("header request failed");
    assert_error_response(&response, 431, "headers_too_large");
}

#[test]
fn request_body_over_limit_returns_413() {
    let server = start_server(fixture_db_path()).expect("start failed");
    let body = oversized_json_object();
    assert!(body.len() > MAX_BODY_BYTES);

    let headers = [("Content-Type", "application/json")];
    let response = server
        .post("/posts", &headers, &body)
        .expect("oversized POST failed");
    assert_error_response(&response, 413, "body_too_large");

    let addr = server.addr();
    let mut chunked = Vec::new();
    begin_request(&mut chunked, "POST", "/posts", addr);
    chunked.extend_from_slice(b"Content-Type: application/json\r\n");
    chunked.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    chunked.extend_from_slice(b"Connection: close\r\n\r\n");
    let chunk_size = format!("{:x}\r\n", body.len());
    chunked.extend_from_slice(chunk_size.as_bytes());
    chunked.extend_from_slice(&body);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");

    let chunked_response = server
        .raw(&chunked)
        .expect("chunked POST failed");
    assert_error_response(&chunked_response, 413, "body_too_large");
}

#[test]
fn response_json_over_limit_returns_507() {
    let dir = temp_dir();
    let prefix = b"{\"blobs\":[{\"id\":1,\"data\":\"";
    let mut db = Vec::new();
    db.extend_from_slice(prefix);
    db.resize(prefix.len() + MAX_BODY_BYTES + 1024, b'a');
    db.extend_from_slice(b"\"}]}");

    let db_path = write_temp_file(dir.path(), "db.json", &db).expect("write");
    let server = start_server(&db_path).expect("start failed");

    let response = server.get("/blobs/1").expect("GET failed");
    assert_error_response(&response, 507, "response_too_large");
}

#[test]
fn connection_limit_closes_excess_connections() {
    let server = start_server(fixture_db_path()).expect("start failed");
    let addr = server.addr();
    let request = format!(
        "OPTIONS /posts HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\n\r\n"
    );

    let mut held = Vec::with_capacity(MAX_CONNECTIONS);
    for index in 0..MAX_CONNECTIONS {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
            .unwrap_or_else(|err| panic!("held connection {index} failed: {err}"));
        stream
            .write_all(request.as_bytes())
            .expect("write failed");
        let head = read_response_head(&mut stream, Duration::from_secs(5))
            .expect("read failed");
        assert!(
            head.starts_with(b"HTTP/1.1 204"),
            "unexpected response on connection {index}: {}",
            String::from_utf8_lossy(&head)
        );
        held.push(stream);
    }

    match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
        Err(err)
            if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
        {
            panic!("excess connection was not refused or closed: {err}");
        }
        Err(_) => {}
        Ok(mut stream) => {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let excess_request = format!(
                "OPTIONS /posts HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            );

            match stream.write_all(excess_request.as_bytes()) {
                Err(err) if is_connection_closed_error(&err) => {}
                Err(err) => panic!("unexpected write error on excess connection: {err}"),
                Ok(()) => {
                    let mut buffer = [0_u8; 128];
                    loop {
                        match stream.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(read) => panic!(
                                "excess connection returned {read} bytes: {}",
                                String::from_utf8_lossy(&buffer[..read])
                            ),
                            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    ErrorKind::TimedOut | ErrorKind::WouldBlock
                                ) =>
                            {
                                panic!("excess connection was not closed in time");
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
}
