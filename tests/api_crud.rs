mod common;

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use common::{
    run_mockharbor, start_server, start_server_with_args, temp_dir, write_temp_db,
    write_temp_file, CommandOutput, HttpResponse, TestServer,
};

fn assert_error(response: &HttpResponse, expected_status: u16, expected_code: &str) {
    assert_eq!(response.status, expected_status);
    assert_eq!(response.header("content-type"), Some("application/json; charset=utf-8"));
    assert!(!response.body.ends_with(b"\n"));
    let value = response.json().expect("error response must be valid JSON");
    let object = value.as_object().expect("error response must be an object");
    assert_eq!(object.len(), 2, "unexpected error object: {value}");
    assert_eq!(object.get("error").and_then(Value::as_str), Some(expected_code));
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .expect("error message must be a string");
    assert!(!message.is_empty());
}

fn assert_json_success(response: &HttpResponse, expected_status: u16) -> Value {
    assert_eq!(response.status, expected_status);
    assert_eq!(response.header("content-type"), Some("application/json; charset=utf-8"));
    assert!(!response.body.ends_with(b"\n"));
    response.json().expect("response body must be valid JSON")
}

fn item_with<'a>(items: &'a [Value], field: &str, expected: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item.get(field).and_then(Value::as_str) == Some(expected))
        .unwrap_or_else(|| panic!("no item with {field}={expected:?}"))
}

fn run_db_process(db_path: &Path) -> CommandOutput {
    let args = [
        OsString::from("--port"),
        OsString::from("0"),
        db_path.as_os_str().to_os_string(),
    ];
    run_mockharbor(args).expect("failed to execute mockharbor")
}

fn assert_db_process_failure(label: &str, db_path: &Path) {
    let output = run_db_process(db_path);
    let stderr = output.stderr_text();
    let stdout = output.stdout_text();
    assert_eq!(output.status.code(), Some(2), "{label}: stderr {stderr}");
    assert!(output.stdout.is_empty(), "{label}: unexpected stdout {stdout}");
    assert!(!output.stderr.is_empty(), "{label}: diagnostic was not written to stderr");
}

fn assert_invalid_db(label: &str, contents: &str) {
    let dir = temp_dir();
    let db_path = write_temp_db(dir.path(), contents).expect("write failed");
    assert_db_process_failure(label, &db_path);
}

fn assert_invalid_db_bytes(label: &str, contents: &[u8]) {
    let dir = temp_dir();
    let db_path = write_temp_file(dir.path(), "db.json", contents).expect("write failed");
    assert_db_process_failure(label, &db_path);
}

fn assert_method_not_allowed(server: &TestServer, method: &str, target: &str, body: &str) {
    let headers = [("Content-Type", "application/json")];
    let response = server.request(method, target, &headers, body.as_bytes()).expect("failed");
    assert_error(&response, 405, "method_not_allowed");
}

fn assert_invalid_body(server: &TestServer, method: &str, target: &str, body: &str) {
    let headers = [("Content-Type", "application/json")];
    let response = server.request(method, target, &headers, body.as_bytes()).expect("failed");
    assert_error(&response, 400, "bad_request");
}

fn assert_conflict(server: &TestServer, method: &str, target: &str, body: &str) {
    let headers = [("Content-Type", "application/json")];
    let response = server.request(method, target, &headers, body.as_bytes()).expect("failed");
    assert_error(&response, 409, "conflict");
}

#[test]
fn invalid_databases_exit_with_status_two() {
    let cases = [
        ("top-level-array", "[]"),
        ("top-level-null", "null"),
        ("collection-number", r#"{"posts": 1}"#),
        ("collection-boolean", r#"{"posts": true}"#),
        ("array-item-scalar", r#"{"posts": [1]}"#),
        ("array-item-array", r#"{"posts": [[]]}"#),
        ("empty-collection-name", r#"{"": []}"#),
        ("collection-name-slash", r#"{"bad/name": []}"#),
        ("collection-name-dot", r#"{"bad.name": []}"#),
        ("collection-name-dotdot", r#"{"..": []}"#),
        ("collection-name-space", r#"{"bad name": []}"#),
        ("collection-name-non-ascii", r#"{"café": []}"#),
        ("duplicate-top-level-key", r#"{"posts": [], "posts": []}"#),
        (
            "duplicate-nested-key",
            r#"{"posts": [{"id": 1, "nested": {"a": 1, "a": 2}}]}"#,
        ),
        ("duplicate-integer-id", r#"{"posts": [{"id": 1}, {"id": 1}]}"#),
        ("duplicate-string-id", r#"{"posts": [{"id": "x"}, {"id": "x"}]}"#),
        ("null-id", r#"{"posts": [{"id": null}]}"#),
        ("float-id", r#"{"posts": [{"id": 1.5}]}"#),
        ("integral-float-id", r#"{"posts": [{"id": 1.0}]}"#),
        ("boolean-id", r#"{"posts": [{"id": true}]}"#),
        ("array-id", r#"{"posts": [{"id": []}]}"#),
        ("object-id", r#"{"posts": [{"id": {}}]}"#),
        ("out-of-range-id", r#"{"posts": [{"id": 9223372036854775808}]}"#),
        ("empty-file", ""),
        ("malformed-json", r#"{"posts": ["#),
        ("trailing-json", r#"{"posts": []} trailing"#),
    ];

    for (label, contents) in cases {
        assert_invalid_db(label, contents);
    }

    assert_invalid_db_bytes("invalid-utf8", &[b'{', 0xff, b'}']);

    let mut deep = String::from("{\"posts\":[{\"id\":1,\"value\":");
    for _ in 0..70 {
        deep.push_str("{\"a\":");
    }
    deep.push('0');
    for _ in 0..70 {
        deep.push('}');
    }
    deep.push_str("}]}");
    assert_invalid_db("depth-over-64", &deep);
}

#[test]
fn empty_database_and_empty_collections_are_valid() {
    let dir = temp_dir();
    let empty_db = write_temp_db(dir.path(), "{}").expect("write failed");
    let empty_server = start_server(&empty_db).expect("start failed");
    let missing = empty_server.get("/not-present").expect("request failed");
    assert_error(&missing, 404, "not_found");
    let missing_collection = empty_server.get("/posts").expect("request failed");
    assert_error(&missing_collection, 404, "not_found");

    let collections_json = br#"{"emptyItems": [], "emptySingleton": {}}"#;
    let db = write_temp_file(dir.path(), "c.json", collections_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let items_response = server.get("/emptyItems").expect("request failed");
    let items = assert_json_success(&items_response, 200);
    assert_eq!(items, json!([]));

    let singleton_response = server.get("/emptySingleton").expect("request failed");
    let singleton = assert_json_success(&singleton_response, 200);
    assert_eq!(singleton, json!({}));
}

#[test]
fn get_collection_items_singletons_and_not_found() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [
            {"id": 1, "title": "first"},
            {"id": "two", "title": "second"}
        ],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let posts_response = server.get("/posts").expect("request failed");
    let posts = assert_json_success(&posts_response, 200);
    let post_items = posts.as_array().expect("posts must be an array");
    assert_eq!(post_items.len(), 2);
    assert_eq!(post_items[0], json!({"id": 1, "title": "first"}));
    assert_eq!(post_items[1], json!({"id": "two", "title": "second"}));

    let item_response = server.get("/posts/1").expect("request failed");
    let item = assert_json_success(&item_response, 200);
    assert_eq!(item, json!({"id": 1, "title": "first"}));

    let string_item_response = server.get("/posts/two").expect("request failed");
    let string_item = assert_json_success(&string_item_response, 200);
    assert_eq!(string_item, json!({"id": "two", "title": "second"}));

    let trailing_response = server.get("/posts/1/").expect("request failed");
    let trailing = assert_json_success(&trailing_response, 200);
    assert_eq!(trailing, item);

    let profile_response = server.get("/profile").expect("request failed");
    let profile = assert_json_success(&profile_response, 200);
    assert_eq!(profile, json!({"name": "Ada"}));

    let missing_item_response = server.get("/posts/secret-missing").expect("request failed");
    assert_error(&missing_item_response, 404, "not_found");
    assert!(!missing_item_response.body_lossy().contains("secret-missing"));

    assert_error(&server.get("/missing").expect("request failed"), 404, "not_found");
    assert_error(&server.get("/posts/3").expect("request failed"), 404, "not_found");
    assert_error(&server.get("/profile/extra").expect("request failed"), 404, "not_found");
}

#[test]
fn generated_ids_and_id_types_are_distinct() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [
            {"id": 0, "label": "zero"},
            {"id": 1, "label": "one"},
            {"id": "1", "label": "string-one"},
            {"id": "01", "label": "string-zero-one"},
            {"id": -1, "label": "negative"},
            {"id": 9223372036854775807, "label": "max"},
            {"label": "generated"}
        ]
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let collection_response = server.get("/posts").expect("request failed");
    let collection = assert_json_success(&collection_response, 200);
    let posts = collection.as_array().expect("posts must be an array");
    assert_eq!(posts.len(), 7);

    let generated = item_with(posts, "label", "generated");
    assert_eq!(generated.get("id").and_then(Value::as_i64), Some(2));

    let integer_one = item_with(posts, "label", "one");
    assert_eq!(integer_one.get("id").and_then(Value::as_i64), Some(1));
    assert!(integer_one.get("id").and_then(Value::as_str).is_none());

    let string_one = item_with(posts, "label", "string-one");
    assert_eq!(string_one.get("id").and_then(Value::as_str), Some("1"));

    let negative = item_with(posts, "label", "negative");
    assert_eq!(negative.get("id").and_then(Value::as_i64), Some(-1));

    let max_item = item_with(posts, "label", "max");
    assert_eq!(max_item.get("id").and_then(Value::as_i64), Some(i64::MAX));

    let path_one_response = server.get("/posts/1").expect("request failed");
    let path_one = assert_json_success(&path_one_response, 200);
    assert_eq!(path_one.get("label").and_then(Value::as_str), Some("one"));

    let padded_response = server.get("/posts/01").expect("request failed");
    let padded = assert_json_success(&padded_response, 200);
    assert_eq!(padded.get("id").and_then(Value::as_str), Some("01"));

    let zero_response = server.get("/posts/0").expect("request failed");
    let zero = assert_json_success(&zero_response, 200);
    assert_eq!(zero.get("id").and_then(Value::as_i64), Some(0));

    let max_path = "/posts/9223372036854775807";
    let max_path_response = server.get(max_path).expect("request failed");
    let max_path_item = assert_json_success(&max_path_response, 200);
    assert_eq!(max_path_item.get("id").and_then(Value::as_i64), Some(i64::MAX));

    assert_error(&server.get("/posts/001").expect("request failed"), 404, "not_found");
    assert_error(&server.get("/posts/-1").expect("request failed"), 404, "not_found");

    let created_json = r#"{"label": "after-generated"}"#;
    let created_response = server.post_json("/posts", created_json).expect("request failed");
    let created = assert_json_success(&created_response, 201);
    assert_eq!(created.get("id").and_then(Value::as_i64), Some(3));
    assert_eq!(created_response.header("location"), Some("/posts/3"));

    let deleted_response = server.delete("/posts/1").expect("request failed");
    let deleted = assert_json_success(&deleted_response, 200);
    assert_eq!(deleted.get("label").and_then(Value::as_str), Some("one"));

    let reuse_json = r#"{"label": "reused"}"#;
    let reuse_response = server.post_json("/posts", reuse_json).expect("request failed");
    let reused = assert_json_success(&reuse_response, 201);
    assert_eq!(reused.get("id").and_then(Value::as_i64), Some(1));
    assert_eq!(reuse_response.header("location"), Some("/posts/1"));

    let after_response = server.get("/posts").expect("request failed");
    let after = assert_json_success(&after_response, 200);
    let after_items = after.as_array().expect("posts must be an array");
    let integer_one_count = after_items
        .iter()
        .filter(|item| item.get("id").and_then(Value::as_i64) == Some(1))
        .count();
    assert_eq!(integer_one_count, 1);

    let string_one_after = item_with(after_items, "label", "string-one");
    assert_eq!(string_one_after.get("id").and_then(Value::as_str), Some("1"));
}

#[test]
fn post_creates_records_and_validates_ids() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [{"id": 0, "title": "zero"}],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let create_json = r#"{"title": "created", "nested": {"a": 1}}"#;
    let create_response = server.post_json("/posts", create_json).expect("request failed");
    let created = assert_json_success(&create_response, 201);
    assert_eq!(created, json!({"id": 1, "title": "created", "nested": {"a": 1}}));
    assert_eq!(create_response.header("location"), Some("/posts/1"));

    let fetched_response = server.get("/posts/1").expect("request failed");
    let fetched = assert_json_success(&fetched_response, 200);
    assert_eq!(fetched, created);

    let int_json = r#"{"id": 10, "title": "int-ten"}"#;
    let int_response = server.post_json("/posts", int_json).expect("request failed");
    let int_created = assert_json_success(&int_response, 201);
    assert_eq!(int_created.get("id").and_then(Value::as_i64), Some(10));
    assert_eq!(int_response.header("location"), Some("/posts/10"));

    let string_ten_json = r#"{"id": "10", "title": "string-ten"}"#;
    let string_ten_response =
        server.post_json("/posts", string_ten_json).expect("request failed");
    let string_ten = assert_json_success(&string_ten_response, 201);
    assert_eq!(string_ten.get("id").and_then(Value::as_str), Some("10"));
    assert!(string_ten.get("id").and_then(Value::as_i64).is_none());
    assert_eq!(string_ten_response.header("location"), Some("/posts/10"));

    assert_conflict(&server, "POST", "/posts", r#"{"id": 10, "title": "dup"}"#);
    assert_conflict(&server, "POST", "/posts", r#"{"id": "10", "title": "dup"}"#);

    let int_ten_response = server.get("/posts/10").expect("request failed");
    let int_ten = assert_json_success(&int_ten_response, 200);
    assert_eq!(int_ten, json!({"id": 10, "title": "int-ten"}));

    let spaced_json = r#"{"id": "a b", "title": "spaced"}"#;
    let spaced_response = server.post_json("/posts", spaced_json).expect("request failed");
    let spaced = assert_json_success(&spaced_response, 201);
    assert_eq!(spaced.get("id").and_then(Value::as_str), Some("a b"));
    assert_eq!(spaced_response.header("location"), Some("/posts/a%20b"));

    let spaced_get_response = server.get("/posts/a%20b").expect("request failed");
    let spaced_get = assert_json_success(&spaced_get_response, 200);
    assert_eq!(spaced_get, spaced);

    assert_invalid_body(&server, "POST", "/posts", r#"{"id": null, "title": "bad"}"#);
    assert_invalid_body(&server, "POST", "/posts", r#"{"id": 1.5, "title": "bad"}"#);
}

#[test]
fn put_replaces_resources_and_enforces_id_rules() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [
            {"id": 1, "title": "one", "nested": {"a": 1, "b": 2}},
            {"id": "s1", "title": "string"}
        ],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let replace_json = r#"{"id": 1, "title": "replaced"}"#;
    let replace_response = server.put_json("/posts/1", replace_json).expect("request failed");
    let replaced = assert_json_success(&replace_response, 200);
    assert_eq!(replaced, json!({"id": 1, "title": "replaced"}));

    let fetched_response = server.get("/posts/1").expect("request failed");
    let fetched = assert_json_success(&fetched_response, 200);
    assert_eq!(fetched, replaced);

    assert_conflict(&server, "PUT", "/posts/1", r#"{"id": "1", "title": "bad"}"#);
    assert_invalid_body(&server, "PUT", "/posts/1", r#"{"title": "missing-id"}"#);

    let unchanged_response = server.get("/posts/1").expect("request failed");
    let unchanged = assert_json_success(&unchanged_response, 200);
    assert_eq!(unchanged, replaced);

    let string_replace_json = r#"{"id": "s1", "title": "string-replaced"}"#;
    let string_response =
        server.put_json("/posts/s1", string_replace_json).expect("request failed");
    let string_replaced = assert_json_success(&string_response, 200);
    assert_eq!(string_replaced, json!({"id": "s1", "title": "string-replaced"}));

    assert_conflict(&server, "PUT", "/posts/s1", r#"{"id": "s2", "title": "bad"}"#);

    let missing_json = r#"{"id": 999, "title": "ghost"}"#;
    let missing_response = server.put_json("/posts/999", missing_json).expect("request failed");
    assert_error(&missing_response, 404, "not_found");
}

#[test]
fn patch_shallow_merges_and_enforces_id_rules() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [
            {"id": 1, "title": "one", "keep": true, "nested": {"a": 1, "b": 2}},
            {"id": "s1", "title": "string", "nested": {"x": 1}}
        ],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let patch_json = r#"{"title": "changed", "nested": {"a": 9}}"#;
    let patch_response = server.patch_json("/posts/1", patch_json).expect("request failed");
    let patched = assert_json_success(&patch_response, 200);
    assert_eq!(patched.get("id").and_then(Value::as_i64), Some(1));
    assert_eq!(patched.get("title").and_then(Value::as_str), Some("changed"));
    assert_eq!(patched.get("keep").and_then(Value::as_bool), Some(true));
    assert_eq!(patched.get("nested").cloned(), Some(json!({"a": 9})));

    let same_id_json = r#"{"id": 1, "title": "same-id"}"#;
    let same_id_response = server.patch_json("/posts/1", same_id_json).expect("request failed");
    let same_id = assert_json_success(&same_id_response, 200);
    assert_eq!(same_id.get("id").and_then(Value::as_i64), Some(1));
    assert_eq!(same_id.get("title").and_then(Value::as_str), Some("same-id"));

    assert_conflict(&server, "PATCH", "/posts/1", r#"{"id": "1", "title": "bad"}"#);
    assert_conflict(&server, "PATCH", "/posts/s1", r#"{"id": "other"}"#);

    let unchanged_response = server.get("/posts/1").expect("request failed");
    let unchanged = assert_json_success(&unchanged_response, 200);
    assert_eq!(unchanged.get("title").and_then(Value::as_str), Some("same-id"));

    let ghost_json = r#"{"title": "ghost"}"#;
    let missing_response = server.patch_json("/posts/404", ghost_json).expect("request failed");
    assert_error(&missing_response, 404, "not_found");
}

#[test]
fn delete_removes_resources_and_returns_previous_record() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [
            {"id": 1, "title": "one", "nested": {"a": 1}},
            {"id": "two", "title": "second"}
        ],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    let delete_response = server.delete("/posts/1").expect("request failed");
    let deleted = assert_json_success(&delete_response, 200);
    assert_eq!(deleted, json!({"id": 1, "title": "one", "nested": {"a": 1}}));

    assert_error(&server.get("/posts/1").expect("request failed"), 404, "not_found");

    let posts_response = server.get("/posts").expect("request failed");
    let posts = assert_json_success(&posts_response, 200);
    let items = posts.as_array().expect("posts must be an array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0], json!({"id": "two", "title": "second"}));

    let repeat_response = server.delete("/posts/1").expect("request failed");
    assert_error(&repeat_response, 404, "not_found");

    let string_delete_response = server.delete("/posts/two").expect("request failed");
    let string_deleted = assert_json_success(&string_delete_response, 200);
    assert_eq!(string_deleted, json!({"id": "two", "title": "second"}));

    let after_response = server.get("/posts").expect("request failed");
    let after = assert_json_success(&after_response, 200);
    assert_eq!(after, json!([]));

    let unknown_delete = server.delete("/posts/missing").expect("request failed");
    assert_error(&unknown_delete, 404, "not_found");
}

#[test]
fn method_not_allowed_and_unknown_routes() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [{"id": 1, "title": "one"}],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    assert_method_not_allowed(&server, "POST", "/posts/1", "{}");
    assert_method_not_allowed(&server, "PUT", "/posts", r#"{"id": 1}"#);
    assert_method_not_allowed(&server, "PATCH", "/posts", "{}");
    assert_method_not_allowed(&server, "DELETE", "/posts", "{}");

    assert_method_not_allowed(&server, "POST", "/profile", "{}");
    assert_method_not_allowed(&server, "PUT", "/profile", r#"{"name": "X"}"#);
    assert_method_not_allowed(&server, "PATCH", "/profile", r#"{"name": "X"}"#);
    assert_method_not_allowed(&server, "DELETE", "/profile", "{}");

    assert_method_not_allowed(&server, "TRACE", "/posts", "{}");

    let unknown_response = server.request("POST", "/unknown", &[], b"{}").expect("failed");
    assert_error(&unknown_response, 404, "not_found");

    let unknown_delete = server.delete("/unknown").expect("request failed");
    assert_error(&unknown_delete, 404, "not_found");
}

#[test]
fn read_only_rejects_all_writes_without_mutation() {
    let dir = temp_dir();
    let db_json = r#"{
        "posts": [{"id": 1, "title": "original"}],
        "profile": {"name": "Ada"}
    }"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server_with_args(&db, ["--read-only"]).expect("start failed");

    assert_method_not_allowed(&server, "POST", "/posts", r#"{"title": "new"}"#);
    assert_method_not_allowed(&server, "PUT", "/posts/1", r#"{"id": 1, "title": "new"}"#);
    assert_method_not_allowed(&server, "PATCH", "/posts/1", r#"{"title": "new"}"#);
    assert_method_not_allowed(&server, "DELETE", "/posts/1", "{}");
    assert_method_not_allowed(&server, "POST", "/profile", "{}");

    let posts_response = server.get("/posts").expect("request failed");
    let posts = assert_json_success(&posts_response, 200);
    let items = posts.as_array().expect("posts must be an array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0], json!({"id": 1, "title": "original"}));

    let profile_response = server.get("/profile").expect("request failed");
    let profile = assert_json_success(&profile_response, 200);
    assert_eq!(profile, json!({"name": "Ada"}));
}

#[test]
fn invalid_json_bodies_are_rejected_without_mutation() {
    let dir = temp_dir();
    let db_json = r#"{"posts": [{"id": 1, "title": "original"}]}"#;
    let db = write_temp_db(dir.path(), db_json).expect("write failed");
    let server = start_server(&db).expect("start failed");

    assert_invalid_body(&server, "POST", "/posts", "{");
    assert_invalid_body(&server, "POST", "/posts", "[]");
    assert_invalid_body(&server, "POST", "/posts", "null");
    assert_invalid_body(&server, "POST", "/posts", "\"text\"");
    assert_invalid_body(&server, "POST", "/posts", r#"{"title": "a", "title": "b"}"#);
    assert_invalid_body(&server, "POST", "/posts", r#"{"title": "x"} trailing"#);
    assert_invalid_body(&server, "PUT", "/posts/1", "{");
    assert_invalid_body(&server, "PATCH", "/posts/1", "[]");

    let posts_response = server.get("/posts").expect("request failed");
    let posts = assert_json_success(&posts_response, 200);
    assert_eq!(posts.as_array().expect("posts must be an array").len(), 1);

    let unchanged_response = server.get("/posts/1").expect("request failed");
    let unchanged = assert_json_success(&unchanged_response, 200);
    assert_eq!(unchanged, json!({"id": 1, "title": "original"}));

    let spaced_json = " \n\t { \"title\": \"spaced\" } \r\n ";
    let spaced_response = server.post_json("/posts", spaced_json).expect("request failed");
    let created = assert_json_success(&spaced_response, 201);
    assert_eq!(created.get("title").and_then(Value::as_str), Some("spaced"));
    assert!(created.get("id").and_then(Value::as_i64).is_some());
}

#[test]
fn writes_stay_in_memory_until_restart() {
    let dir = temp_dir();
    let original = br#"{"posts":[{"id":1,"title":"original"}]}"#;
    let db = write_temp_file(dir.path(), "db.json", original).expect("write failed");
    let before = fs::read(&db).expect("read failed");

    {
        let server = start_server(&db).expect("start failed");

        let create_json = r#"{"title": "temporary"}"#;
        let create_response = server.post_json("/posts", create_json).expect("request failed");
        let created = assert_json_success(&create_response, 201);
        let created_id = created
            .get("id")
            .and_then(Value::as_i64)
            .expect("generated id must be an integer");
        let target = format!("/posts/{created_id}");
        assert_eq!(create_response.header("location"), Some(target.as_str()));

        let patch_json = r#"{"title": "changed"}"#;
        let patch_response = server.patch_json("/posts/1", patch_json).expect("request failed");
        let patched = assert_json_success(&patch_response, 200);
        assert_eq!(patched.get("title").and_then(Value::as_str), Some("changed"));

        let delete_response = server.delete(&target).expect("request failed");
        let deleted = assert_json_success(&delete_response, 200);
        assert_eq!(deleted.get("id").and_then(Value::as_i64), Some(created_id));

        assert_eq!(fs::read(&db).expect("read failed"), before);
    }

    let restarted = start_server(&db).expect("start failed");
    let posts_response = restarted.get("/posts").expect("request failed");
    let posts = assert_json_success(&posts_response, 200);
    assert_eq!(posts, json!([{"id": 1, "title": "original"}]));
    assert_eq!(fs::read(&db).expect("read failed"), before);
}
