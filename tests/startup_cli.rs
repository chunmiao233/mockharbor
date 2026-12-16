mod common;

use std::ffi::{OsStr, OsString};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;

const INVALID_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_MEDIAN_LIMIT: Duration = Duration::from_secs(1);

fn run_short<I, S>(args: I) -> io::Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(args, None, INVALID_COMMAND_TIMEOUT)
}

fn run_with_db(extra_args: &[&str], db: &Path) -> io::Result<CommandOutput> {
    let mut args: Vec<OsString> = extra_args
        .iter()
        .map(|arg| OsString::from(*arg))
        .collect();
    args.push(db.as_os_str().to_os_string());
    run_short(args)
}

fn run_with_zero_port(db: &Path) -> io::Result<CommandOutput> {
    run_short([
        OsString::from("--port"),
        OsString::from("0"),
        db.as_os_str().to_os_string(),
    ])
}

fn run_with_piped_stdin<I, S>(args: I, data: &[u8]) -> io::Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut process = spawn_raw_with_stdin(args)?;
    let _ = process.write_stdin(data);
    process.close_stdin();
    let status = process.wait_for_exit(INVALID_COMMAND_TIMEOUT)?;
    let stdout = process.stdout_bytes();
    let stderr = process.stderr_bytes();
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn assert_failure(output: &CommandOutput, expected_code: i32, context: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "{context}: unexpected exit status {:?}; stdout: {:?}; stderr: {:?}",
        output.status,
        output.stdout_text(),
        output.stderr_text()
    );
    assert!(
        output.stdout.is_empty(),
        "{context}: failing invocation wrote to stdout: {:?}",
        output.stdout_text()
    );
    assert!(
        !output.stderr.is_empty(),
        "{context}: failing invocation produced no stderr diagnostic"
    );
}

fn deep_nested_db(depth: usize) -> Vec<u8> {
    let mut text = String::from("{\"posts\":[{\"id\":1,\"deep\":");
    for _ in 0..depth {
        text.push_str("{\"x\":");
    }
    text.push('0');
    for _ in 0..depth {
        text.push('}');
    }
    text.push_str("}]}");
    text.into_bytes()
}

#[test]
fn help_and_version_exit_zero() -> io::Result<()> {
    let help = run_short(["--help"])?;
    assert_eq!(
        help.status.code(),
        Some(0),
        "help failed; stderr: {}",
        help.stderr_text()
    );
    assert!(
        help.stderr.is_empty(),
        "help wrote to stderr: {}",
        help.stderr_text()
    );

    let help_text = help.stdout_utf8()?;
    assert!(help_text.contains("Usage:"), "help lacks usage: {help_text}");

    let required_options = [
        "--host",
        "--port",
        "--delay",
        "--static",
        "--routes",
        "--no-cors",
        "--read-only",
        "--watch",
        "--help",
        "--version",
    ];
    for option in required_options {
        assert!(
            help_text.contains(option),
            "help is missing {option}: {help_text}"
        );
    }

    let version = run_short(["--version"])?;
    assert_eq!(
        version.status.code(),
        Some(0),
        "version failed; stderr: {}",
        version.stderr_text()
    );
    assert!(
        version.stderr.is_empty(),
        "version wrote to stderr: {}",
        version.stderr_text()
    );
    assert_eq!(version.stdout_utf8()?, "mockharbor 0.1.0\n");

    Ok(())
}

#[test]
fn invalid_arguments_exit_two() -> io::Result<()> {
    let no_args = run_short(Vec::<OsString>::new())?;
    assert_failure(&no_args, 2, "no arguments");

    let missing_db = run_short(["--port", "0"])?;
    assert_failure(&missing_db, 2, "missing DB with options");

    let missing_port_value = run_short(["--port"])?;
    assert_failure(&missing_port_value, 2, "missing --port value");

    let db = fixture_db_path();
    let cases: Vec<Vec<&str>> = vec![
        vec!["--unknown", "--port", "0"],
        vec!["--host", "localhost", "--port", "0"],
        vec!["--host", "999.999.999.999", "--port", "0"],
        vec!["--host", "", "--port", "0"],
        vec!["--host", "--port", "0"],
        vec!["--port=65536"],
        vec!["--port=-1"],
        vec!["--port=abc"],
        vec!["--port="],
        vec!["--delay=60001", "--port", "0"],
        vec!["--delay=-1", "--port", "0"],
        vec!["--delay=abc", "--port", "0"],
        vec!["--delay", "--port", "0"],
        vec!["--static", "--port", "0"],
        vec!["--routes", "--port", "0"],
        vec!["--port", "0", "extra-positional"],
    ];

    for extra_args in &cases {
        let output = run_with_db(extra_args, &db)?;
        let context = format!("invalid arguments {extra_args:?}");
        assert_failure(&output, 2, &context);
    }

    Ok(())
}

#[test]
fn invalid_database_files_exit_two() -> io::Result<()> {
    let dir = temp_dir();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("malformed.json", b"{".to_vec()),
        ("empty.json", Vec::new()),
        ("whitespace_only.json", b" \n\t\r".to_vec()),
        ("trailing_data.json", b"{} {}".to_vec()),
        ("truncated.json", b"{\"posts\":[".to_vec()),
        ("top_level_array.json", b"[]".to_vec()),
        ("top_level_string.json", b"\"x\"".to_vec()),
        ("top_level_number.json", b"123".to_vec()),
        ("top_level_bool.json", b"true".to_vec()),
        ("top_level_null.json", b"null".to_vec()),
        ("collection_number.json", b"{\"posts\":1}".to_vec()),
        ("collection_string.json", b"{\"posts\":\"x\"}".to_vec()),
        ("collection_bool.json", b"{\"posts\":true}".to_vec()),
        ("collection_null.json", b"{\"posts\":null}".to_vec()),
        ("item_scalar.json", b"{\"posts\":[1]}".to_vec()),
        ("item_null.json", b"{\"posts\":[null]}".to_vec()),
        ("item_array.json", b"{\"posts\":[[]]}".to_vec()),
        (
            "duplicate_top_level_key.json",
            b"{\"posts\":[],\"posts\":[]}".to_vec(),
        ),
        (
            "duplicate_nested_key.json",
            b"{\"posts\":[{\"id\":1,\"meta\":{\"a\":1,\"a\":2}}]}".to_vec(),
        ),
        ("bad_key_empty.json", b"{\"\":[]}".to_vec()),
        ("bad_key_space.json", b"{\"bad key\":[]}".to_vec()),
        ("bad_key_slash.json", b"{\"bad/name\":[]}".to_vec()),
        ("bad_key_dot.json", b"{\"bad.name\":[]}".to_vec()),
        ("bad_key_dot_segment.json", b"{\"..\":[]}".to_vec()),
        (
            "bad_key_non_ascii.json",
            "{\"café\":[]}".as_bytes().to_vec(),
        ),
        (
            "duplicate_integer_id.json",
            b"{\"posts\":[{\"id\":1},{\"id\":1}]}".to_vec(),
        ),
        (
            "duplicate_string_id.json",
            b"{\"posts\":[{\"id\":\"a\"},{\"id\":\"a\"}]}".to_vec(),
        ),
        ("null_id.json", b"{\"posts\":[{\"id\":null}]}".to_vec()),
        ("float_id.json", b"{\"posts\":[{\"id\":1.0}]}".to_vec()),
        ("boolean_id.json", b"{\"posts\":[{\"id\":true}]}".to_vec()),
        ("array_id.json", b"{\"posts\":[{\"id\":[]}]}".to_vec()),
        ("object_id.json", b"{\"posts\":[{\"id\":{}}]}".to_vec()),
        (
            "out_of_range_positive_id.json",
            b"{\"posts\":[{\"id\":9223372036854775808}]}".to_vec(),
        ),
        (
            "out_of_range_negative_id.json",
            b"{\"posts\":[{\"id\":-9223372036854775809}]}".to_vec(),
        ),
        ("invalid_utf8.json", vec![0xff, 0xfe, 0xfd]),
        ("deep_nesting.json", deep_nested_db(100)),
    ];

    for (name, contents) in cases {
        let path = write_temp_file(dir.path(), name, contents)?;
        let output = run_with_zero_port(&path)?;
        let context = format!("invalid database case {name}");
        assert_failure(&output, 2, &context);
    }

    Ok(())
}

#[test]
fn missing_database_path_exits_two() -> io::Result<()> {
    let dir = temp_dir();

    let missing = dir.path().join("missing.json");
    let missing_output = run_with_zero_port(&missing)?;
    assert_failure(&missing_output, 2, "missing database file");

    let directory_output = run_with_zero_port(dir.path())?;
    assert_failure(&directory_output, 2, "database path is a directory");

    Ok(())
}

#[test]
fn bind_failure_exits_one() -> io::Result<()> {
    let listener = TcpListener::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
    ))?;
    let port = listener.local_addr()?.port();
    let db = fixture_db_path();

    let output = run_short([
        OsString::from("--host"),
        OsString::from("127.0.0.1"),
        OsString::from("--port"),
        OsString::from(port.to_string()),
        db.into_os_string(),
    ])?;

    assert_failure(&output, 1, "bind conflict");
    drop(listener);
    Ok(())
}

#[test]
fn default_listening_line_is_unique_and_flushed() -> io::Result<()> {
    let mut server = start_server(fixture_db_path())?;
    let bound = server.bound_addr();

    assert_eq!(bound.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(bound.port(), 0);

    let expected = format!("Listening on http://127.0.0.1:{}", bound.port());
    assert_eq!(server.startup_line(), expected.as_str());

    let raw = server.startup_line_raw().to_vec();
    assert!(raw.ends_with(b"\n"), "missing newline: {raw:?}");
    assert_eq!(raw.iter().filter(|byte| **byte == b'\n').count(), 1);
    assert_eq!(server.process().stdout_seen_lines().len(), 1);
    assert_eq!(
        server.process().stdout_bytes().as_slice(),
        raw.as_slice()
    );

    assert!(
        server
            .process_mut()
            .try_wait_stdout_line(Duration::from_millis(200))?
            .is_none(),
        "unexpected extra stdout after listening line"
    );

    let response = server.get("/posts")?;
    assert_eq!(response.status, 200);

    assert!(
        server
            .process_mut()
            .try_wait_stdout_line(Duration::from_millis(100))?
            .is_none(),
        "unexpected stdout produced while serving a request"
    );
    assert_eq!(server.process().stdout_seen_lines().len(), 1);
    assert_eq!(
        server.process().stdout_bytes().as_slice(),
        raw.as_slice()
    );

    Ok(())
}

#[test]
fn ipv6_listening_line_uses_brackets() -> io::Result<()> {
    let server = start_server_with_args(
        fixture_db_path(),
        ["--host", "::1", "--port", "0"],
    )?;
    let bound = server.bound_addr();

    assert_eq!(bound.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));

    let expected = format!("Listening on http://[::1]:{}", bound.port());
    assert_eq!(server.startup_line(), expected.as_str());

    let response = server.get("/posts")?;
    assert_eq!(response.status, 200);

    Ok(())
}

#[test]
fn stdin_does_not_listen_before_eof() -> io::Result<()> {
    let mut process = spawn_raw_with_stdin([
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "-",
    ])?;

    process.write_stdin(
        b"{\"posts\":[{\"id\":1,\"title\":\"stdin\"}]}",
    )?;

    assert!(
        process
            .try_wait_stdout_line(Duration::from_millis(500))?
            .is_none(),
        "server announced listening before stdin EOF"
    );

    process.close_stdin();
    let raw_line = process.wait_for_stdout_line(STARTUP_TIMEOUT)?;
    let line_text =
        std::str::from_utf8(&raw_line).expect("listening line is valid UTF-8");
    let addr = parse_listening_line(line_text)?;

    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_ne!(addr.port(), 0);

    let expected = format!("Listening on http://127.0.0.1:{}", addr.port());
    assert_eq!(
        line_text.trim_end_matches(|ch| ch == '\r' || ch == '\n'),
        expected.as_str()
    );

    let response = http_request(addr, "GET", "/posts", &[], &[])?;
    assert_eq!(response.status, 200);

    let body = response.json()?;
    let items = body
        .as_array()
        .expect("GET /posts must return a JSON array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"].as_i64(), Some(1));
    assert_eq!(items[0]["title"].as_str(), Some("stdin"));

    assert!(
        process
            .try_wait_stdout_line(Duration::from_millis(100))?
            .is_none(),
        "unexpected extra stdout after stdin startup"
    );
    assert_eq!(process.stdout_seen_lines().len(), 1);
    assert_eq!(process.stdout_bytes().as_slice(), raw_line.as_slice());

    process.kill();
    Ok(())
}

#[test]
fn invalid_stdin_databases_exit_two() -> io::Result<()> {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("malformed", b"{".to_vec()),
        ("top_level_array", b"[]".to_vec()),
        ("top_level_null", b"null".to_vec()),
        ("invalid_utf8", vec![0xff, 0xfe]),
        (
            "duplicate_key",
            b"{\"posts\":[],\"posts\":[]}".to_vec(),
        ),
    ];

    for (name, data) in cases {
        let output = run_with_piped_stdin(["--port", "0", "-"], &data)?;
        let context = format!("invalid stdin database {name}");
        assert_failure(&output, 2, &context);
    }

    Ok(())
}

#[test]
fn watch_with_stdin_is_rejected() -> io::Result<()> {
    let output = run_with_piped_stdin(
        ["--watch", "--port", "0", "-"],
        b"{}",
    )?;
    assert_failure(&output, 2, "--watch with stdin");
    Ok(())
}

#[test]
fn empty_database_startup_median_is_under_one_second() -> io::Result<()> {
    let dir = temp_dir();
    let db = write_temp_db(dir.path(), "{}")?;
    let mut durations = Vec::with_capacity(10);

    for _ in 0..10 {
        let args = [
            OsString::from("--host"),
            OsString::from("127.0.0.1"),
            OsString::from("--port"),
            OsString::from("0"),
            db.as_os_str().to_os_string(),
        ];

        let started = Instant::now();
        let mut process = spawn_raw(args)?;
        let raw_line = process.wait_for_stdout_line(STARTUP_TIMEOUT)?;
        let elapsed = started.elapsed();

        let line_text =
            std::str::from_utf8(&raw_line).expect("listening line is valid UTF-8");
        let addr = parse_listening_line(line_text)?;
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_ne!(addr.port(), 0);

        durations.push(elapsed);
        process.kill();
    }

    assert_eq!(durations.len(), 10);
    durations.sort();
    let median = (durations[4] + durations[5]) / 2;
    assert!(
        median <= STARTUP_MEDIAN_LIMIT,
        "median startup time {median:?} exceeded {STARTUP_MEDIAN_LIMIT:?}; samples: {durations:?}"
    );

    Ok(())
}
