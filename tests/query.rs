mod common;

use std::io;

use serde_json::{json, Value};
use tempfile::TempDir;

use common::{start_server, temp_dir, write_temp_db, HttpResponse, TestServer};

const TEST_DB: &str = r#"{
  "posts": [
    {
      "id": 1,
      "title": "Alpha One",
      "tag": "a",
      "views": 10,
      "rank": 30,
      "published": true,
      "author": {"name": "Leanne", "age": 30},
      "meta": {"x": 1},
      "labels": ["a", "b"],
      "userId": 1
    },
    {
      "id": 2,
      "title": "Beta",
      "tag": "b",
      "views": 20,
      "rank": 10,
      "published": false,
      "author": {"name": "Ervin", "age": 25},
      "meta": {"x": 2},
      "labels": ["b"],
      "userId": 2
    },
    {
      "id": 3,
      "title": "Gamma",
      "tag": "a",
      "views": 20,
      "rank": 30,
      "published": true,
      "author": {"name": "Leanne", "age": 35},
      "meta": {"x": 1},
      "labels": ["a", "b"],
      "userId": 1
    },
    {
      "id": 4,
      "title": "Delta",
      "tag": "c",
      "views": 5,
      "published": false,
      "author": {"name": "Clementine", "age": 30},
      "meta": {"x": 3},
      "labels": ["c"],
      "userId": 3
    },
    {
      "id": 5,
      "title": "Epsilon",
      "tag": "a",
      "views": 10,
      "rank": 20,
      "published": true,
      "author": {"name": "Leanne", "age": 30},
      "meta": {"x": 1},
      "labels": ["a"],
      "userId": 99
    }
  ],
  "users": [
    {"id": 1, "name": "Alice", "age": 30},
    {"id": 2, "name": "Bob", "age": 25},
    {"id": 3, "name": "Carol", "age": 35}
  ],
  "comments": [
    {"id": 1, "postId": 1, "body": "first"},
    {"id": 2, "postId": 2, "body": "second"},
    {"id": 3, "postId": 1, "body": "third"},
    {"id": 4, "postId": 99, "body": "orphan"}
  ],
  "mixed": [
    {"id": 1, "value": "s"},
    {"id": 2, "value": null},
    {"id": 3, "value": true},
    {"id": 4, "value": 2},
    {"id": 5, "value": [1]},
    {"id": 6, "value": {"a": 1}},
    {"id": 7},
    {"id": 8, "value": false}
  ],
  "tags": [
    {"id": 1, "name": "x"}
  ],
  "operator_fields": [
    {"id": 1, "_like": "Alpha", "_ne": 10, "_gte": 10, "_lte": 20},
    {"id": 2, "_like": "Beta", "_ne": 20, "_gte": 20, "_lte": 5}
  ]
}"#;

const POST_FIELDS: &[&str] = &[
    "id",
    "title",
    "tag",
    "views",
    "rank",
    "published",
    "author",
    "meta",
    "labels",
    "userId",
];

const COMMENT_FIELDS: &[&str] = &["id", "postId", "body"];

fn start_test_server() -> io::Result<(TempDir, TestServer)> {
    let dir = temp_dir();
    let db_path = write_temp_db(dir.path(), TEST_DB)?;
    let server = start_server(&db_path)?;
    Ok((dir, server))
}

fn record_id(record: &Value) -> i64 {
    record
        .get("id")
        .and_then(Value::as_i64)
        .expect("record id must be an integer")
}

fn record_ids(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .expect("expected JSON array")
        .iter()
        .map(record_id)
        .collect()
}

fn assert_record_ids(body: &Value, expected: &[i64]) {
    assert_eq!(record_ids(body).as_slice(), expected);
}

fn assert_ids(server: &TestServer, target: &str, expected: &[i64]) -> io::Result<()> {
    let response = server.get(target)?;
    assert_eq!(response.status, 200, "GET {target}");
    let body = response.json()?;
    assert_record_ids(&body, expected);
    Ok(())
}

fn assert_error(response: &HttpResponse, status: u16, code: &str) -> io::Result<()> {
    assert_eq!(response.status, status);
    assert_eq!(response.header("Content-Type"), Some("application/json; charset=utf-8"));
    let body: Value = response.json()?;
    assert_eq!(body.get("error").and_then(Value::as_str), Some(code));
    let message = body.get("message").and_then(Value::as_str).expect("missing message");
    assert!(!message.is_empty());
    Ok(())
}

fn assert_bad_request(server: &TestServer, target: &str) -> io::Result<()> {
    let response = server.get(target)?;
    assert_error(&response, 400, "bad_request")
}

fn assert_offset_slice(
    server: &TestServer,
    target: &str,
    expected: &[i64],
    total: &str,
) -> io::Result<()> {
    let response = server.get(target)?;
    assert_eq!(response.status, 200, "GET {target}");
    let body = response.json()?;
    assert_record_ids(&body, expected);
    assert_eq!(response.header("X-Total-Count"), Some(total), "GET {target}");
    assert!(response.header("Link").is_none(), "GET {target}");
    Ok(())
}

#[derive(Debug)]
struct LinkEntry {
    url: String,
    rel: String,
}

fn parse_links(value: &str) -> Vec<LinkEntry> {
    let mut entries = Vec::new();
    for raw in value.split(',') {
        let part = raw.trim();
        let Some(open) = part.find('<') else {
            continue;
        };
        let Some(close_offset) = part[open + 1..].find('>') else {
            continue;
        };
        let close = open + 1 + close_offset;
        let url = part[open + 1..close].to_owned();
        let Some(rel_pos) = part.find("rel=\"") else {
            continue;
        };
        let rel_start = rel_pos + 5;
        let Some(rel_end_offset) = part[rel_start..].find('"') else {
            continue;
        };
        let rel = part[rel_start..rel_start + rel_end_offset].to_owned();
        entries.push(LinkEntry { url, rel });
    }
    entries
}

fn find_link<'a>(links: &'a [LinkEntry], rel: &str) -> Option<&'a LinkEntry> {
    links.iter().find(|entry| entry.rel == rel)
}

fn assert_page_link(links: &[LinkEntry], rel: &str, page: i64, extra_query: &[&str]) {
    let entry = match find_link(links, rel) {
        Some(entry) => entry,
        None => panic!("missing Link rel={rel}: {links:?}"),
    };
    let page_fragment = format!("_page={page}");
    let url = &entry.url;
    assert!(
        url.contains(page_fragment.as_str()),
        "Link rel={rel} URL {url} is missing {page_fragment}"
    );
    assert_eq!(
        url.matches("_page=").count(),
        1,
        "Link rel={rel} URL {url} must contain exactly one _page parameter"
    );
    for &fragment in extra_query {
        assert!(
            url.contains(fragment),
            "Link rel={rel} URL {url} is missing {fragment}"
        );
    }
}

fn extra_field_value<'a>(item: &'a Value, known: &[&str]) -> &'a Value {
    let object = item.as_object().expect("record must be an object");
    let mut extras = object.iter().filter(|(key, _)| !known.contains(&key.as_str()));
    let (_, value) = extras.next().expect("expected an expanded field");
    assert!(extras.next().is_none(), "expected exactly one expanded field");
    value
}

#[test]
fn filters_support_or_dot_paths_and_nested_values() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    assert_ids(&server, "/posts?tag=a", &[1, 3, 5])?;
    assert_ids(&server, "/posts?tag=a&tag=b", &[1, 2, 3, 5])?;
    assert_ids(&server, "/posts?tag=a&tag=b&views=20", &[2, 3])?;
    assert_ids(&server, "/posts?tag=a&views=20", &[3])?;
    assert_ids(&server, "/posts?author.name=Leanne", &[1, 3, 5])?;
    assert_ids(&server, "/posts?author.name=Leanne&views=10", &[1, 5])?;
    assert_ids(&server, "/posts?author%2Ename=Leanne", &[1, 3, 5])?;
    assert_ids(&server, "/posts?author.missing=x", &[])?;
    assert_ids(&server, "/posts?title=Alpha+One", &[1])?;
    assert_ids(&server, "/posts?title=Alpha%20One", &[1])?;
    assert_ids(&server, "/posts?published=true", &[1, 3, 5])?;
    assert_ids(&server, "/posts?published=false", &[2, 4])?;
    assert_ids(&server, "/posts?views=20", &[2, 3])?;
    assert_ids(&server, "/posts?meta=%7B%22x%22%3A1%7D", &[1, 3, 5])?;
    assert_ids(
        &server,
        "/posts?labels=%5B%22a%22%2C%22b%22%5D",
        &[1, 3],
    )?;

    Ok(())
}

#[test]
fn unsupported_operators_are_treated_as_literal_fields() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    for target in [
        "/posts?title_like=Alpha",
        "/posts?_like=Alpha",
        "/posts?views_ne=10",
        "/posts?_ne=10",
        "/posts?views_gte=10",
        "/posts?_gte=10",
        "/posts?views_lte=20",
        "/posts?_lte=20",
    ] {
        assert_ids(&server, target, &[])?;
    }

    assert_ids(&server, "/operator_fields?_like=Alpha", &[1])?;
    assert_ids(&server, "/operator_fields?_like=Missing", &[])?;
    assert_ids(&server, "/operator_fields?_ne=10", &[1])?;
    assert_ids(&server, "/operator_fields?_ne=999", &[])?;
    assert_ids(&server, "/operator_fields?_gte=20", &[2])?;
    assert_ids(&server, "/operator_fields?_gte=999", &[])?;
    assert_ids(&server, "/operator_fields?_lte=5", &[2])?;
    assert_ids(&server, "/operator_fields?_lte=999", &[])?;

    Ok(())
}

#[test]
fn sorting_is_stable_and_handles_missing_and_multiple_fields() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    assert_ids(&server, "/posts?_sort=views", &[4, 1, 5, 2, 3])?;
    assert_ids(
        &server,
        "/posts?_sort=views&_order=desc",
        &[2, 3, 1, 5, 4],
    )?;
    assert_ids(
        &server,
        "/posts?_sort=tag,id&_order=desc",
        &[4, 2, 5, 3, 1],
    )?;
    assert_ids(
        &server,
        "/posts?_sort=id&_order=asc&_order=DESC",
        &[5, 4, 3, 2, 1],
    )?;
    assert_ids(
        &server,
        "/posts?_sort=author.name,id",
        &[4, 2, 1, 3, 5],
    )?;
    assert_ids(&server, "/posts?_sort=rank", &[4, 2, 5, 1, 3])?;

    Ok(())
}

#[test]
fn sorting_uses_json_type_order_with_missing_first() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    assert_ids(
        &server,
        "/mixed?_sort=value",
        &[7, 2, 8, 3, 4, 1, 5, 6],
    )?;

    Ok(())
}

#[test]
fn page_and_limit_pagination_sets_total_and_links() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    let response = server.get("/posts?_page=1&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[1, 2]);
    assert_eq!(response.header("X-Total-Count"), Some("5"));
    let link_header = response.header("Link").expect("missing Link header");
    let links = parse_links(link_header);
    assert_page_link(&links, "first", 1, &["_limit=2"]);
    assert_page_link(&links, "next", 2, &["_limit=2"]);
    assert_page_link(&links, "last", 3, &["_limit=2"]);
    assert!(find_link(&links, "prev").is_none());

    let response = server.get("/posts?_page=2&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[3, 4]);
    assert_eq!(response.header("X-Total-Count"), Some("5"));
    let link_header = response.header("Link").expect("missing Link header");
    let links = parse_links(link_header);
    assert_page_link(&links, "first", 1, &["_limit=2"]);
    assert_page_link(&links, "prev", 1, &["_limit=2"]);
    assert_page_link(&links, "next", 3, &["_limit=2"]);
    assert_page_link(&links, "last", 3, &["_limit=2"]);

    let response = server.get("/posts?_page=3&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[5]);
    assert_eq!(response.header("X-Total-Count"), Some("5"));
    let link_header = response.header("Link").expect("missing Link header");
    let links = parse_links(link_header);
    assert_page_link(&links, "first", 1, &["_limit=2"]);
    assert_page_link(&links, "prev", 2, &["_limit=2"]);
    assert_page_link(&links, "last", 3, &["_limit=2"]);
    assert!(find_link(&links, "next").is_none());

    let response = server.get("/posts?tag=a&_sort=id&_order=desc&_page=1&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[5, 3]);
    assert_eq!(response.header("X-Total-Count"), Some("3"));
    let link_header = response.header("Link").expect("missing Link header");
    let links = parse_links(link_header);
    let preserved = ["_limit=2", "tag=a", "_sort=id", "_order=desc"];
    assert_page_link(&links, "first", 1, &preserved);
    assert_page_link(&links, "next", 2, &preserved);
    assert_page_link(&links, "last", 2, &preserved);
    assert!(find_link(&links, "prev").is_none());

    let response = server.get("/posts?_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[1, 2]);
    assert!(response.header("X-Total-Count").is_none());
    assert!(response.header("Link").is_none());

    let response = server.get("/posts?_limit=0")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[]);
    assert!(response.header("X-Total-Count").is_none());
    assert!(response.header("Link").is_none());

    let response = server.get("/posts?_page=1&_limit=0")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[]);
    assert_eq!(response.header("X-Total-Count"), Some("5"));
    if let Some(link) = response.header("Link") {
        assert!(parse_links(link).is_empty(), "unexpected Link header: {link}");
    }

    let response = server.get("/posts?tag=zzz&_page=1&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[]);
    assert_eq!(response.header("X-Total-Count"), Some("0"));
    if let Some(link) = response.header("Link") {
        assert!(parse_links(link).is_empty(), "unexpected Link header: {link}");
    }

    let response = server.get("/posts?_page=4&_limit=2")?;
    assert_eq!(response.status, 200);
    let body = response.json()?;
    assert_record_ids(&body, &[]);
    assert_eq!(response.header("X-Total-Count"), Some("5"));

    Ok(())
}

#[test]
fn offset_pagination_uses_start_end_and_limit() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    assert_offset_slice(&server, "/posts?_start=1&_end=4", &[2, 3, 4], "5")?;
    assert_offset_slice(&server, "/posts?_start=2", &[3, 4, 5], "5")?;
    assert_offset_slice(&server, "/posts?_end=2", &[1, 2], "5")?;
    assert_offset_slice(&server, "/posts?_start=2&_limit=2", &[3, 4], "5")?;
    assert_offset_slice(&server, "/posts?_start=3&_end=3", &[], "5")?;
    assert_offset_slice(
        &server,
        "/posts?tag=a&_sort=id&_order=desc&_start=1&_end=3",
        &[3, 1],
        "3",
    )?;

    Ok(())
}

#[test]
fn embed_and_expand_apply_derived_relations() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    let response = server.get("/posts?_embed=comments")?;
    assert_eq!(response.status, 200);
    let embed_body = response.json()?;
    let embedded_posts = embed_body
        .as_array()
        .expect("posts response must be an array");
    assert_eq!(embedded_posts.len(), 5);

    for post in embedded_posts {
        let id = record_id(post);
        let embedded = post
            .get("comments")
            .and_then(Value::as_array)
            .expect("post must include comments array");
        let embedded_ids: Vec<i64> = embedded.iter().map(record_id).collect();
        let expected = match id {
            1 => vec![1, 3],
            2 => vec![2],
            3 | 4 | 5 => Vec::new(),
            _ => panic!("unexpected post id {id}"),
        };
        assert_eq!(embedded_ids, expected, "post {id}");
        if id == 1 {
            assert_eq!(
                embedded[0].get("body").and_then(Value::as_str),
                Some("first")
            );
        }
    }

    let response = server.get("/posts?_expand=users")?;
    assert_eq!(response.status, 200);
    let expand_body = response.json()?;
    let expanded_posts = expand_body
        .as_array()
        .expect("posts response must be an array");
    assert_eq!(expanded_posts.len(), 5);

    for post in expanded_posts {
        let id = record_id(post);
        let expanded = extra_field_value(post, POST_FIELDS);
        match id {
            1 | 3 => {
                let expected = json!({"id": 1, "name": "Alice", "age": 30});
                assert_eq!(expanded, &expected);
            }
            2 => {
                let expected = json!({"id": 2, "name": "Bob", "age": 25});
                assert_eq!(expanded, &expected);
            }
            4 => {
                let expected = json!({"id": 3, "name": "Carol", "age": 35});
                assert_eq!(expanded, &expected);
            }
            5 => assert!(expanded.is_null()),
            _ => panic!("unexpected post id {id}"),
        }
    }

    let response = server.get("/comments?_expand=posts")?;
    assert_eq!(response.status, 200);
    let comments_body = response.json()?;
    let expanded_comments = comments_body
        .as_array()
        .expect("comments response must be an array");
    assert_eq!(expanded_comments.len(), 4);

    for comment in expanded_comments {
        let id = record_id(comment);
        let expanded = extra_field_value(comment, COMMENT_FIELDS);
        match id {
            1 | 3 => {
                assert_eq!(expanded.get("id").and_then(Value::as_i64), Some(1));
                assert_eq!(
                    expanded.get("title").and_then(Value::as_str),
                    Some("Alpha One")
                );
            }
            2 => {
                assert_eq!(expanded.get("id").and_then(Value::as_i64), Some(2));
                assert_eq!(
                    expanded.get("title").and_then(Value::as_str),
                    Some("Beta")
                );
            }
            4 => assert!(expanded.is_null()),
            _ => panic!("unexpected comment id {id}"),
        }
    }

    Ok(())
}

#[test]
fn relation_queries_reject_unknown_collections_and_item_routes() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    assert_bad_request(&server, "/posts?_embed=missing")?;
    assert_bad_request(&server, "/posts?_expand=missing")?;
    assert_bad_request(&server, "/posts/1?_embed=comments")?;
    assert_bad_request(&server, "/posts/1?_expand=users")?;

    let too_many = "/posts?_embed=comments&_embed=users&_embed=mixed&_embed=posts&_embed=tags";
    assert_bad_request(&server, too_many)?;

    Ok(())
}

#[test]
fn invalid_query_encoding_and_length_return_bad_request() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    for target in [
        "/posts?tag=%ZZ",
        "/posts?tag=%",
        "/posts?tag=%2",
        "/posts?tag=%C3%28",
        "/posts?%FF=1",
    ] {
        assert_bad_request(&server, target)?;
    }

    let padding = "a".repeat(8192);
    let long_query = format!("/posts?x={padding}");
    assert_bad_request(&server, &long_query)?;

    Ok(())
}

#[test]
fn invalid_pagination_sort_and_order_return_bad_request() -> io::Result<()> {
    let (_dir, server) = start_test_server()?;

    for target in [
        "/posts?_page=0",
        "/posts?_page=01",
        "/posts?_page=-1",
        "/posts?_page=abc",
        "/posts?_page=1000001",
        "/posts?_limit=01",
        "/posts?_limit=-1",
        "/posts?_limit=abc",
        "/posts?_limit=1000001",
        "/posts?_page=1&_start=0",
        "/posts?_page=1&_end=2",
        "/posts?_start=4&_end=2",
        "/posts?_start=-1",
        "/posts?_end=-1",
        "/posts?_sort=",
        "/posts?_sort=id,",
        "/posts?_sort=,id",
        "/posts?_sort=id,,tag",
        "/posts?_sort=a,b,c,d,e,f,g,h,i",
        "/posts?_sort=author..name",
        "/posts?_sort=id&_order=sideways",
        "/posts?_order=sideways",
        "/posts?_order=",
    ] {
        assert_bad_request(&server, target)?;
    }

    Ok(())
}
