mod common;

use std::fs;

use serde_json::Value;

use common::{fixture_db_path, start_server, HttpResponse};

fn assert_json_response(response: &HttpResponse, expected_status: u16) -> Value {
    assert_eq!(response.version, "HTTP/1.1");
    assert_eq!(response.status, expected_status);
    assert_eq!(
        response.header("Content-Type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(response.header("Access-Control-Allow-Origin"), Some("*"));

    assert!(!response.body.is_empty(), "JSON response body is empty");
    assert!(
        !response.body.starts_with(&[0xEF, 0xBB, 0xBF]),
        "JSON response must not contain a BOM"
    );
    assert!(
        !response.body[0].is_ascii_whitespace(),
        "JSON response must start with a structural character"
    );
    assert!(
        !response.body[response.body.len() - 1].is_ascii_whitespace(),
        "JSON response must not end with whitespace"
    );

    let content_length = response
        .header("Content-Length")
        .expect("JSON response is missing Content-Length")
        .parse::<usize>()
        .expect("Content-Length is not a valid integer");
    assert_eq!(content_length, response.body.len());

    response
        .json()
        .expect("response body is not valid JSON")
}

#[test]
fn minimum_acceptance_requests_and_in_memory_persistence() {
    let db_path = fixture_db_path();
    let original_bytes = fs::read(&db_path).expect("failed to read fixture database");
    let original_db: Value =
        serde_json::from_slice(&original_bytes).expect("fixture database is not valid JSON");
    let original_posts: Vec<Value> = original_db
        .get("posts")
        .and_then(Value::as_array)
        .expect("fixture database has no posts collection")
        .to_vec();

    assert!(original_posts.len() >= 2);
    assert_eq!(original_posts[0]["id"], Value::from(1));
    assert_eq!(original_posts[1]["id"], Value::from(2));
    let original_posts_value = Value::Array(original_posts.clone());

    let mut server = start_server(&db_path).expect("failed to start mockharbor");

    let response = server
        .get("/posts")
        .expect("GET /posts failed at transport level");
    let body = assert_json_response(&response, 200);
    assert_eq!(body, original_posts_value);

    let response = server
        .get("/posts/1")
        .expect("GET /posts/1 failed at transport level");
    let body = assert_json_response(&response, 200);
    assert_eq!(body, original_posts[0]);

    let query_target =
        "/posts?user.id=1&_sort=id&_order=desc&_page=1&_limit=2";
    let response = server
        .get(query_target)
        .expect("filtered and paginated GET failed at transport level");
    assert_eq!(response.header("X-Total-Count"), Some("2"));
    let link = response
        .header("Link")
        .expect("paginated response is missing Link header");
    assert!(link.contains("first"), "Link header is missing first: {link}");
    assert!(link.contains("last"), "Link header is missing last: {link}");
    assert!(!link.contains("prev"), "Link header unexpectedly has prev: {link}");
    assert!(!link.contains("next"), "Link header unexpectedly has next: {link}");
    assert!(link.contains("_page=1"), "Link header did not preserve _page: {link}");
    assert!(link.contains("user.id=1"), "Link header did not preserve user.id: {link}");
    assert!(link.contains("_sort=id"), "Link header did not preserve _sort: {link}");
    assert!(link.contains("_order=desc"), "Link header did not preserve _order: {link}");
    assert!(link.contains("_limit=2"), "Link header did not preserve _limit: {link}");
    let body = assert_json_response(&response, 200);
    let expected_query =
        Value::Array(vec![original_posts[1].clone(), original_posts[0].clone()]);
    assert_eq!(body, expected_query);

    let response = server
        .post_json("/posts", r#"{"title":"new"}"#)
        .expect("POST /posts failed at transport level");
    assert_eq!(response.header("Location"), Some("/posts/6"));
    let body = assert_json_response(&response, 201);
    let mut expected_created = serde_json::Map::new();
    expected_created.insert("title".to_owned(), Value::String("new".to_owned()));
    expected_created.insert("id".to_owned(), Value::from(6));
    assert_eq!(body, Value::Object(expected_created));

    let response = server
        .patch_json("/posts/1", r#"{"title":"changed"}"#)
        .expect("PATCH /posts/1 failed at transport level");
    let body = assert_json_response(&response, 200);
    let mut expected_updated = original_posts[0].clone();
    expected_updated["title"] = Value::String("changed".to_owned());
    assert_eq!(body, expected_updated);

    let response = server
        .delete("/posts/1")
        .expect("DELETE /posts/1 failed at transport level");
    let body = assert_json_response(&response, 200);
    assert_eq!(body, expected_updated);

    let response = server
        .get("/posts/1")
        .expect("GET deleted item failed at transport level");
    let error = assert_json_response(&response, 404);
    let error_object = error
        .as_object()
        .expect("error response body is not a JSON object");
    assert_eq!(error_object.len(), 2);
    assert_eq!(
        error_object.get("error").and_then(Value::as_str),
        Some("not_found")
    );
    let message = error_object
        .get("message")
        .and_then(Value::as_str)
        .expect("error response is missing message");
    assert!(!message.is_empty());

    let bytes_after_requests =
        fs::read(&db_path).expect("failed to read fixture database after requests");
    assert_eq!(bytes_after_requests, original_bytes);

    server.kill();

    let bytes_after_stop =
        fs::read(&db_path).expect("failed to read fixture database after server stop");
    assert_eq!(bytes_after_stop, original_bytes);

    let mut restarted =
        start_server(&db_path).expect("failed to restart mockharbor with fixture database");

    let response = restarted
        .get("/posts")
        .expect("GET /posts after restart failed at transport level");
    let body = assert_json_response(&response, 200);
    assert_eq!(body, original_posts_value);

    let response = restarted
        .get("/posts/1")
        .expect("GET /posts/1 after restart failed at transport level");
    let body = assert_json_response(&response, 200);
    assert_eq!(body, original_posts[0]);

    restarted.kill();

    let final_bytes =
        fs::read(&db_path).expect("failed to read fixture database after restart");
    assert_eq!(final_bytes, original_bytes);
}
