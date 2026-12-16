mod common;

use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::Path;

use common::*;

const STATIC_DB: &str = r#"{"posts":[]}"#;

const ROUTING_DB: &str = r#"{
    "posts": [
        {"id": 1, "title": "post-one"},
        {"id": "a b", "title": "space-id"},
        {"id": "what?", "title": "question-id"}
    ],
    "users": [
        {"id": 1, "name": "alice"}
    ]
}"#;

const ROUTING_MAP: &str = r#"{
    "/fixed/static": "/posts",
    "/:a/static": "/users",
    "/lex/:x": "/posts",
    "/:x/lex": "/users",
    "/users": "/posts",
    "/alias": "/posts",
    "/alias/:id": "/posts/:id"
}"#;

fn server_args(routes: Option<&Path>, static_dir: Option<&Path>) -> Vec<OsString> {
    let mut args = Vec::new();
    if let Some(path) = routes {
        args.push(OsString::from("--routes"));
        args.push(path.as_os_str().to_os_string());
    }
    if let Some(path) = static_dir {
        args.push(OsString::from("--static"));
        args.push(path.as_os_str().to_os_string());
    }
    args
}

fn run_with_routes(db: &Path, routes: &Path) -> io::Result<CommandOutput> {
    let mut args = vec![OsString::from("--port"), OsString::from("0")];
    args.extend(server_args(Some(routes), None));
    args.push(db.as_os_str().to_os_string());
    run_mockharbor(args)
}

fn media_type(response: &HttpResponse) -> &str {
    let Some(header) = response.header("Content-Type") else {
        panic!("missing Content-Type header");
    };
    header.split(';').next().unwrap_or_default().trim()
}

fn is_accepted_media_type(accepted: &[&str], actual: &str) -> bool {
    for &candidate in accepted {
        if actual.eq_ignore_ascii_case(candidate) {
            return true;
        }
    }
    false
}

fn assert_content_type(response: &HttpResponse, accepted: &[&str]) {
    let actual = media_type(response);
    let is_accepted = is_accepted_media_type(accepted, actual);
    assert!(is_accepted, "unexpected Content-Type {actual:?}");
}

fn assert_ok_body(response: &HttpResponse, expected_body: &[u8]) {
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_slice(), expected_body);
}

fn assert_error(
    response: &HttpResponse,
    expected_status: u16,
    expected_code: &str,
) -> io::Result<()> {
    assert_eq!(response.status, expected_status);
    let value = response.json()?;
    assert_eq!(value["error"].as_str(), Some(expected_code));
    let message = value["message"].as_str();
    assert!(message.is_some_and(|text| !text.is_empty()));
    Ok(())
}

fn assert_rejected(response: &HttpResponse, forbidden: &str) {
    assert!(response.status >= 400);
    assert!(!response.body_lossy().contains(forbidden));
}

#[test]
fn static_index_mime_missing_and_write_methods() -> io::Result<()> {
    let tmp = temp_dir();
    let db = write_temp_db(tmp.path(), STATIC_DB)?;
    let static_dir = tmp.path().join("static");
    fs::create_dir_all(&static_dir)?;

    write_temp_file(&static_dir, "index.html", b"root-index")?;
    write_temp_file(&static_dir, "sub/index.html", b"sub-index")?;
    fs::create_dir_all(static_dir.join("noindex"))?;
    write_temp_file(&static_dir, "style.css", b"css")?;
    write_temp_file(&static_dir, "app.js", b"js")?;
    write_temp_file(&static_dir, "data.json", b"{}")?;
    write_temp_file(&static_dir, "note.txt", b"plain")?;
    write_temp_file(&static_dir, "icon.svg", b"svg")?;
    write_temp_file(&static_dir, "pixel.png", b"png")?;
    write_temp_file(&static_dir, "photo.jpg", b"jpg")?;
    write_temp_file(&static_dir, "photo.jpeg", b"jpeg")?;
    write_temp_file(&static_dir, "anim.gif", b"gif")?;
    write_temp_file(&static_dir, "favicon.ico", b"ico")?;
    write_temp_file(&static_dir, "module.wasm", b"\0asm")?;
    write_temp_file(&static_dir, "blob.bin", b"blob")?;

    let args = server_args(None, Some(&static_dir));
    let server = start_server_with_args(&db, args)?;

    let root_get = server.get("/")?;
    assert_ok_body(&root_get, b"root-index");
    assert_content_type(&root_get, &["text/html"]);
    assert!(root_get.header("Content-Length").is_some());

    let root_head = server.head("/")?;
    assert_eq!(root_head.status, 200);
    assert!(root_head.body.is_empty());
    let head_type = root_head.header("Content-Type");
    let get_type = root_get.header("Content-Type");
    assert_eq!(head_type, get_type);
    let head_length = root_head.header("Content-Length");
    let get_length = root_get.header("Content-Length");
    assert_eq!(head_length, get_length);

    let response = server.get("/index.html")?;
    assert_ok_body(&response, b"root-index");
    assert_content_type(&response, &["text/html"]);

    let response = server.get("/sub")?;
    assert_ok_body(&response, b"sub-index");
    assert_content_type(&response, &["text/html"]);

    let response = server.get("/sub/")?;
    assert_ok_body(&response, b"sub-index");
    assert_content_type(&response, &["text/html"]);

    let response = server.get("/noindex")?;
    assert_error(&response, 404, "not_found")?;

    let response = server.get("/style.css")?;
    assert_ok_body(&response, b"css");
    assert_content_type(&response, &["text/css"]);

    let response = server.get("/app.js")?;
    assert_ok_body(&response, b"js");
    let accepted = ["text/javascript", "application/javascript"];
    assert_content_type(&response, &accepted);

    let response = server.get("/data.json")?;
    assert_ok_body(&response, b"{}");
    assert_content_type(&response, &["application/json"]);

    let response = server.get("/note.txt")?;
    assert_ok_body(&response, b"plain");
    assert_content_type(&response, &["text/plain"]);

    let response = server.get("/icon.svg")?;
    assert_ok_body(&response, b"svg");
    assert_content_type(&response, &["image/svg+xml"]);

    let response = server.get("/pixel.png")?;
    assert_ok_body(&response, b"png");
    assert_content_type(&response, &["image/png"]);

    let response = server.get("/photo.jpg")?;
    assert_ok_body(&response, b"jpg");
    assert_content_type(&response, &["image/jpeg"]);

    let response = server.get("/photo.jpeg")?;
    assert_ok_body(&response, b"jpeg");
    assert_content_type(&response, &["image/jpeg"]);

    let response = server.get("/anim.gif")?;
    assert_ok_body(&response, b"gif");
    assert_content_type(&response, &["image/gif"]);

    let response = server.get("/favicon.ico")?;
    assert_ok_body(&response, b"ico");
    let accepted = ["image/x-icon", "image/vnd.microsoft.icon"];
    assert_content_type(&response, &accepted);

    let response = server.get("/module.wasm")?;
    assert_ok_body(&response, b"\0asm");
    assert_content_type(&response, &["application/wasm"]);

    let response = server.get("/blob.bin")?;
    assert_ok_body(&response, b"blob");
    let accepted = ["application/octet-stream"];
    assert_content_type(&response, &accepted);

    let response = server.get("/missing.txt")?;
    assert_error(&response, 404, "not_found")?;

    for method in ["POST", "PUT", "PATCH"] {
        let response = server.request(
            method,
            "/note.txt",
            &[("Content-Type", "application/json")],
            b"{}",
        )?;
        assert_error(&response, 405, "method_not_allowed")?;
    }

    let response = server.delete("/note.txt")?;
    assert_error(&response, 405, "method_not_allowed")?;

    Ok(())
}

#[test]
fn static_rejects_traversal_backslash_nul_symlinks_and_non_regular_files() -> io::Result<()> {
    let tmp = temp_dir();
    let db = write_temp_db(tmp.path(), STATIC_DB)?;
    let static_dir = tmp.path().join("static");
    fs::create_dir_all(&static_dir)?;

    write_temp_file(&static_dir, "safe.txt", b"SAFE-STATIC")?;
    write_temp_file(&static_dir, "sub/inside.txt", b"inside")?;
    fs::create_dir_all(static_dir.join("empty-dir"))?;
    write_temp_file(tmp.path(), "secret.txt", b"TOP-SECRET")?;

    let args = server_args(None, Some(&static_dir));
    let server = start_server_with_args(&db, args)?;

    let response = server.get("/safe.txt")?;
    assert_ok_body(&response, b"SAFE-STATIC");

    let traversal_cases = [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/sub/../secret.txt",
        "/sub/%2e%2e/secret.txt",
        "/./safe.txt",
        "/%2e/safe.txt",
        "/sub%5C..%5Csecret.txt",
        "/%5Csecret.txt",
        "/safe.txt%00",
        "/safe.txt%00.txt",
    ];

    for target in traversal_cases {
        let response = server.get(target)?;
        assert_rejected(&response, "TOP-SECRET");
    }

    let response = server.get("/empty-dir")?;
    assert_error(&response, 404, "not_found")?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let out_target = tmp.path().join("secret.txt");
        let out_link = static_dir.join("link-out.txt");
        symlink(out_target, out_link)?;

        let response = server.get("/link-out.txt")?;
        assert_rejected(&response, "TOP-SECRET");

        let in_target = static_dir.join("safe.txt");
        let in_link = static_dir.join("link-in.txt");
        symlink(in_target, in_link)?;

        let response = server.get("/link-in.txt")?;
        assert_rejected(&response, "SAFE-STATIC");

        let socket_path = static_dir.join("not-regular.sock");
        let _listener = UnixListener::bind(&socket_path)?;
        let response = server.get("/not-regular.sock")?;
        assert_rejected(&response, "TOP-SECRET");
    }

    Ok(())
}

#[test]
fn static_file_over_32_mib_returns_413() -> io::Result<()> {
    let tmp = temp_dir();
    let db = write_temp_db(tmp.path(), STATIC_DB)?;
    let static_dir = tmp.path().join("static");
    fs::create_dir_all(&static_dir)?;

    let large_path = static_dir.join("large.bin");
    {
        let large_file = File::create(&large_path)?;
        large_file.set_len(32_u64 * 1024 * 1024 + 1)?;
    }

    let args = server_args(None, Some(&static_dir));
    let server = start_server_with_args(&db, args)?;
    let response = server.get("/large.bin")?;
    assert_error(&response, 413, "body_too_large")?;

    Ok(())
}

#[test]
fn custom_routes_priority_placeholders_and_static_fallback() -> io::Result<()> {
    let tmp = temp_dir();
    let db = write_temp_db(tmp.path(), ROUTING_DB)?;
    let routes = tmp.path().join("routes.json");
    fs::write(&routes, ROUTING_MAP)?;

    let static_dir = tmp.path().join("static");
    fs::create_dir_all(&static_dir)?;
    write_temp_file(&static_dir, "index.html", b"STATIC INDEX")?;
    write_temp_file(&static_dir, "posts", b"STATIC POSTS")?;
    write_temp_file(&static_dir, "alias", b"STATIC ALIAS")?;
    write_temp_file(&static_dir, "plain.txt", b"PLAIN STATIC")?;

    let args = server_args(Some(&routes), Some(&static_dir));
    let server = start_server_with_args(&db, args)?;

    let fixed = server.get_value("/fixed/static")?;
    assert_eq!(fixed[0]["title"].as_str(), Some("post-one"));

    let lex = server.get_value("/lex/lex")?;
    assert_eq!(lex[0]["name"].as_str(), Some("alice"));

    let custom_users = server.get_value("/users")?;
    assert_eq!(custom_users[0]["title"].as_str(), Some("post-one"));

    let native_posts = server.get_value("/posts")?;
    assert_eq!(native_posts[0]["title"].as_str(), Some("post-one"));

    let alias_posts = server.get_value("/alias")?;
    assert_eq!(alias_posts[0]["title"].as_str(), Some("post-one"));

    let static_fallback = server.get("/plain.txt")?;
    assert_eq!(static_fallback.status, 200);
    assert_eq!(static_fallback.body.as_slice(), b"PLAIN STATIC");

    let root_static = server.get("/")?;
    assert_eq!(root_static.status, 200);
    assert_eq!(root_static.body.as_slice(), b"STATIC INDEX");

    let space_item = server.get_value("/alias/a%20b")?;
    assert_eq!(space_item["id"].as_str(), Some("a b"));
    assert_eq!(space_item["title"].as_str(), Some("space-id"));

    let question_item = server.get_value("/alias/what%3F")?;
    assert_eq!(question_item["id"].as_str(), Some("what?"));
    assert_eq!(question_item["title"].as_str(), Some("question-id"));

    let native_item = server.get_value("/posts/1")?;
    assert_eq!(native_item["title"].as_str(), Some("post-one"));

    let created = server.post_json("/alias", r#"{"title":"created-via-alias"}"#)?;
    assert_eq!(created.status, 201);
    let created_value = created.json()?;
    let created_title = created_value["title"].as_str();
    assert_eq!(created_title, Some("created-via-alias"));

    let posts_after_create = server.get_value("/posts")?;
    let posts_array = posts_after_create.as_array().unwrap();
    let mut created_in_posts = false;
    for post in posts_array {
        if post["title"].as_str() == Some("created-via-alias") {
            created_in_posts = true;
            break;
        }
    }
    assert!(created_in_posts);

    Ok(())
}

#[test]
fn invalid_route_mappings_fail_at_startup() -> io::Result<()> {
    let tmp = temp_dir();
    let db = write_temp_db(tmp.path(), r#"{"posts":[],"users":[]}"#)?;

    let cases = [
        ("invalid-json", "{not-json"),
        ("duplicate-pattern", r#"{"/dup":"/posts","/dup":"/users"}"#),
        ("empty-segment", r#"{"/a//b":"/posts"}"#),
        ("query-in-pattern", r#"{"/a?x=1":"/posts"}"#),
        ("fragment-in-pattern", r#"{"/a#frag":"/posts"}"#),
        ("dot-segment", r#"{"/a/../b":"/posts"}"#),
        ("missing-leading-slash", r#"{"a":"/posts"}"#),
        (
            "unbound-target-placeholder",
            r#"{"/a/:id":"/posts/:other"}"#,
        ),
        ("missing-target", r#"{"/a":"/does-not-exist"}"#),
        ("target-not-api", r#"{"/a":"/posts/1/extra"}"#),
    ];

    for (index, (label, routes_text)) in cases.into_iter().enumerate() {
        let route_file = tmp.path().join(format!("routes-{index}.json"));
        fs::write(&route_file, routes_text)?;

        let output = run_with_routes(&db, &route_file)?;
        assert!(!output.status.success(), "{label}");
        assert!(!output.stdout_text().contains("Listening on http://"));
        assert!(!output.stderr.is_empty());
    }

    let missing_routes = tmp.path().join("missing-routes.json");
    let output = run_with_routes(&db, &missing_routes)?;
    assert!(!output.status.success());
    assert!(!output.stdout_text().contains("Listening on http://"));
    assert!(!output.stderr.is_empty());

    Ok(())
}
