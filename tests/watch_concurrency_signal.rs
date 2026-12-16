mod common;

use std::collections::BTreeSet;
use std::fs;
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use common::*;

fn parse_json(text: &str) -> Value {
    serde_json::from_str(text).expect("failed to parse test JSON")
}

fn wait_for_json_update<F>(server: &TestServer, target: &str, predicate: F)
where
    F: Fn(&Value) -> bool,
{
    let deadline = Deadline::after(Duration::from_secs(5));
    let mut last = Value::Null;

    loop {
        match server.get_value(target) {
            Ok(value) => {
                if predicate(&value) {
                    return;
                }
                last = value;
            }
            Err(err) => panic!("GET {target} failed: {err}"),
        }

        if deadline.is_expired() {
            panic!("timed out waiting for {target}; last value: {last}");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn wait_for_stderr_growth(server: &TestServer, baseline: usize, timeout: Duration) {
    let deadline = Deadline::after(timeout);

    loop {
        let bytes = server.process().stderr_bytes();
        if bytes.len() > baseline {
            return;
        }
        if deadline.is_expired() {
            panic!("timed out waiting for watch error on stderr");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[test]
fn watch_reloads_valid_database_update() {
    let dir = temp_dir();
    let initial = r#"{"posts":[{"id":1,"title":"before"}],"comments":[]}"#;
    let db = write_temp_db(dir.path(), initial).expect("write db");
    let server = start_server_with_args(&db, ["--watch"]).expect("start server");

    let before = parse_json(r#"[{"id":1,"title":"before"}]"#);
    assert_eq!(server.get_value("/posts").expect("get initial posts"), before);

    let updated = r#"{"posts":[{"id":1,"title":"after-reload"}],"comments":[]}"#;
    assert_ne!(updated.len(), initial.len());
    fs::write(&db, updated).expect("write updated db");

    let expected_posts = parse_json(r#"[{"id":1,"title":"after-reload"}]"#);
    wait_for_json_update(&server, "/posts", |value| value == &expected_posts);
}

#[test]
fn watch_retains_snapshot_on_invalid_update_and_recovers() {
    let dir = temp_dir();
    let initial = r#"{"posts":[{"id":1,"title":"stable"}],"comments":[]}"#;
    let db = write_temp_db(dir.path(), initial).expect("write db");
    let server = start_server_with_args(&db, ["--watch"]).expect("start server");

    let stable = parse_json(r#"[{"id":1,"title":"stable"}]"#);
    assert_eq!(server.get_value("/posts").expect("get posts"), stable);

    let baseline = server.process().stderr_bytes().len();
    let invalid = r#"{ "posts": [ {"id": 1"#;
    assert_ne!(invalid.len(), initial.len());
    fs::write(&db, invalid).expect("write invalid db");

    assert_eq!(server.get_value("/posts").expect("get posts"), stable);
    wait_for_stderr_growth(&server, baseline, Duration::from_secs(5));
    thread::sleep(Duration::from_millis(250));
    let error_bytes = server.process().stderr_bytes();
    assert!(error_bytes.len() > baseline);

    assert_eq!(server.get_value("/posts").expect("get posts"), stable);
    thread::sleep(Duration::from_millis(250));
    let repeated_bytes = server.process().stderr_bytes();
    assert_eq!(
        repeated_bytes,
        error_bytes,
        "watch error must be logged once"
    );

    let recovered = r#"{"posts":[{"id":1,"title":"recovered"}],"comments":[]}"#;
    assert_ne!(recovered.len(), invalid.len());
    fs::write(&db, recovered).expect("write recovered db");

    let expected_posts = parse_json(r#"[{"id":1,"title":"recovered"}]"#);
    wait_for_json_update(&server, "/posts", |value| value == &expected_posts);
}

#[test]
fn twenty_concurrent_posts_do_not_lose_updates() {
    const WRITERS: usize = 20;

    let dir = temp_dir();
    let db = write_temp_db(dir.path(), r#"{"posts":[],"comments":[]}"#)
        .expect("write db");
    let server = start_server(db).expect("start server");
    let addr = server.addr();
    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let (sender, receiver) = mpsc::channel();
    let mut handles = Vec::with_capacity(WRITERS);

    for index in 0..WRITERS {
        let barrier = Arc::clone(&barrier);
        let sender = sender.clone();
        handles.push(thread::spawn(move || {
            let _ = barrier.wait();
            let body = format!(
                r#"{{"title":"worker-{index}","index":{index}}}"#
            );
            let result = http_request(
                addr,
                "POST",
                "/posts",
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            );
            let _ = sender.send((index, result));
        }));
    }

    drop(sender);
    let _ = barrier.wait();

    let receive_deadline = Deadline::after(Duration::from_secs(20));
    let mut response_ids = BTreeSet::new();
    let mut seen_indices = BTreeSet::new();

    for _ in 0..WRITERS {
        let remaining = receive_deadline.remaining();
        if remaining.is_zero() {
            panic!("timed out waiting for concurrent write responses");
        }

        let received = receiver.recv_timeout(remaining);
        let (index, result) = received.expect("writer response missing");
        let response = result.expect("concurrent POST failed");
        assert_eq!(response.status, 201);
        let location = response.header("Location").expect("missing Location");
        assert!(location.starts_with("/posts/"), "unexpected Location");
        let value = response.json().expect("invalid POST response");
        let expected_title = format!("worker-{index}");
        assert_eq!(
            value.get("title").and_then(Value::as_str),
            Some(expected_title.as_str())
        );
        assert_eq!(
            value.get("index").and_then(Value::as_u64),
            Some(index as u64)
        );
        let id = value.get("id").expect("missing id");
        assert!(id.is_i64() || id.is_u64());
        assert!(response_ids.insert(id.to_string()));
        assert!(seen_indices.insert(index));
    }

    for handle in handles {
        handle.join().expect("writer thread panicked");
    }
    assert_eq!(seen_indices.len(), WRITERS);

    let records_value = server.get_value("/posts").expect("get posts");
    let records = records_value.as_array().expect("posts is not an array");
    assert_eq!(records.len(), WRITERS, "lost concurrent writes");

    let final_ids: BTreeSet<String> = records
        .iter()
        .map(|record| record.get("id").expect("missing id").to_string())
        .collect();
    assert_eq!(final_ids, response_ids);
    assert_eq!(final_ids.len(), WRITERS);

    let final_titles: BTreeSet<String> = records
        .iter()
        .filter_map(|record| record.get("title").and_then(Value::as_str))
        .map(String::from)
        .collect();
    let expected_titles: BTreeSet<String> = (0..WRITERS)
        .map(|index| format!("worker-{index}"))
        .collect();
    assert_eq!(final_titles, expected_titles);
}

#[test]
fn writes_stay_in_memory_and_restart_uses_original_file() {
    let dir = temp_dir();
    let initial_text = r#"{"posts":[{"id":1,"title":"original"}]}"#;
    let db = write_temp_db(dir.path(), initial_text).expect("write db");
    let original_bytes = fs::read(&db).expect("read db");

    let mut server = start_server(&db).expect("start server");
    let created = server
        .post_json("/posts", r#"{"title":"memory-only"}"#)
        .expect("POST");
    assert_eq!(created.status, 201);
    let created_body = created.json().expect("parse POST response");
    assert_eq!(
        created_body.get("title").and_then(Value::as_str),
        Some("memory-only")
    );
    let created_id_value = created_body
        .get("id")
        .expect("POST response missing id");
    assert!(created_id_value.is_i64() || created_id_value.is_u64());
    let created_id = created_id_value.to_string();

    let patched = server
        .patch_json("/posts/1", r#"{"title":"patched"}"#)
        .expect("PATCH");
    assert_eq!(patched.status, 200);

    let delete_target = format!("/posts/{created_id}");
    let deleted = server.delete(&delete_target).expect("DELETE");
    assert_eq!(deleted.status, 200);

    let live_posts = server.get_value("/posts").expect("GET live posts");
    let live_records = live_posts.as_array().expect("posts is not an array");
    assert_eq!(live_records.len(), 1);
    assert_eq!(
        live_records[0].get("title").and_then(Value::as_str),
        Some("patched")
    );

    assert_eq!(fs::read(&db).expect("read db"), original_bytes);
    server.kill();
    drop(server);
    assert_eq!(fs::read(&db).expect("read db after stop"), original_bytes);

    let server_restarted = start_server(&db).expect("restart server");
    let restarted_posts = server_restarted
        .get_value("/posts")
        .expect("get posts");
    let expected_posts = parse_json(r#"[{"id":1,"title":"original"}]"#);
    assert_eq!(restarted_posts, expected_posts);
    assert_eq!(fs::read(&db).expect("read db after restart"), original_bytes);
}

#[cfg(unix)]
fn wait_for_new_connection_rejection(
    addr: std::net::SocketAddr,
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Deadline::after(timeout);

    loop {
        match std::net::TcpStream::connect_timeout(
            &addr,
            Duration::from_millis(100),
        ) {
            Ok(stream) => drop(stream),
            Err(_) => return Ok(()),
        }

        if deadline.is_expired() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "server kept accepting TCP connections after signal",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
fn verify_signal_shutdown(send_signal: fn(&TestServer) -> std::io::Result<()>) {
    let dir = temp_dir();
    let db = write_temp_db(dir.path(), r#"{"posts":[]}"#).expect("write db");
    let mut server = start_server_with_args(db, ["--delay", "3000"])
        .expect("start server");
    let addr = server.addr();

    let request_handle = thread::spawn(move || {
        http_request_timeout(addr, "GET", "/posts", &[], &[], Duration::from_secs(8))
    });

    thread::sleep(Duration::from_millis(250));
    assert!(
        !request_handle.is_finished(),
        "request finished before signal"
    );

    send_signal(&server).expect("failed to signal");
    let exit_deadline = Deadline::after(STOP_TIMEOUT);

    let rejection =
        wait_for_new_connection_rejection(addr, Duration::from_millis(1500));
    rejection.expect("still accepting");

    let exit_result = server.wait_for_exit_until(exit_deadline);
    let _exit_status = exit_result.expect("exit within 5s");

    match request_handle.join() {
        Ok(Ok(response)) => {
            assert_eq!(response.status, 200, "in-flight request failed");
        }
        Ok(Err(_)) => {}
        Err(_) => panic!("request thread panicked"),
    }
}

#[cfg(unix)]
#[test]
fn sigint_stops_accepting_and_exits_within_five_seconds() {
    verify_signal_shutdown(TestServer::send_sigint);
}

#[cfg(unix)]
#[test]
fn sigterm_stops_accepting_and_exits_within_five_seconds() {
    verify_signal_shutdown(TestServer::send_sigterm);
}
