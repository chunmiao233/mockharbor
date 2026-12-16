#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream,
};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
pub const STOP_TIMEOUT: Duration = Duration::from_secs(5);
pub const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub const SIGNAL_INT: i32 = 2;
pub const SIGNAL_TERM: i32 = 15;

const READ_CHUNK: usize = 8192;
const MAX_HEADER_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    ends_at: Instant,
}

impl Deadline {
    pub fn after(duration: Duration) -> Self {
        Self {
            ends_at: Instant::now() + duration,
        }
    }

    pub fn remaining(&self) -> Duration {
        self.ends_at.saturating_duration_since(Instant::now())
    }

    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.ends_at
    }

    pub fn check(&self, action: &str) -> io::Result<Duration> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("deadline exceeded while {action}"),
            ))
        } else {
            Ok(remaining)
        }
    }
}

pub fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn repo_root() -> PathBuf {
    manifest_dir()
}

pub fn fixture_path(name: impl AsRef<Path>) -> PathBuf {
    repo_root().join("fixtures").join(name)
}

pub fn fixture_db_path() -> PathBuf {
    fixture_path("db.json")
}

pub fn binary_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mockharbor"))
}

pub fn temp_dir() -> TempDir {
    tempfile::tempdir().expect("failed to create temporary directory")
}

pub fn write_temp_file(
    dir: &Path,
    relative: impl AsRef<Path>,
    contents: impl AsRef<[u8]>,
) -> io::Result<PathBuf> {
    let path = dir.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, contents)?;
    Ok(path)
}

pub fn write_temp_db(dir: &Path, json: &str) -> io::Result<PathBuf> {
    write_temp_file(dir, "db.json", json.as_bytes())
}

pub fn free_port() -> u16 {
    free_port_on(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .expect("failed to obtain an available local port")
}

pub fn free_port_on(ip: IpAddr) -> io::Result<u16> {
    let listener = TcpListener::bind(SocketAddr::new(ip, 0))?;
    Ok(listener.local_addr()?.port())
}

pub fn url_for_addr(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

pub fn parse_listening_line(line: &str) -> io::Result<SocketAddr> {
    let trimmed = line.trim_end_matches(|ch| ch == '\r' || ch == '\n');
    let rest = trimmed
        .strip_prefix("Listening on http://")
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "stdout line is not a listening announcement",
            )
        })?;

    if let Some(after_bracket) = rest.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']').ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "malformed bracketed IPv6 listening address",
            )
        })?;
        if !tail.starts_with(':') {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "missing port after IPv6 listening address",
            ));
        }
        let ip = host.parse::<Ipv6Addr>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid IPv6 listening address '{host}': {err}"),
            )
        })?;
        let port = parse_listening_port(&tail[1..])?;
        Ok(SocketAddr::new(IpAddr::V6(ip), port))
    } else {
        let (host, port_text) = rest.rsplit_once(':').ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "missing port in listening announcement",
            )
        })?;
        let ip = host.parse::<Ipv4Addr>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid IPv4 listening address '{host}': {err}"),
            )
        })?;
        let port = parse_listening_port(port_text)?;
        Ok(SocketAddr::new(IpAddr::V4(ip), port))
    }
}

fn parse_listening_port(text: &str) -> io::Result<u16> {
    let port = text.parse::<u16>().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid listening port '{text}': {err}"),
        )
    })?;
    if port == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "listening announcement reported port 0",
        ));
    }
    Ok(port)
}

fn normalize_connect_addr(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    SocketAddr::new(ip, addr.port())
}

fn append_shared(buffer: &Arc<Mutex<Vec<u8>>>, bytes: &[u8]) {
    if let Ok(mut guard) = buffer.lock() {
        guard.extend_from_slice(bytes);
    }
}

fn snapshot_shared(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    match buffer.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => Vec::new(),
    }
}

fn spawn_stdout_reader<R>(
    reader: R,
) -> (
    mpsc::Receiver<Vec<u8>>,
    Arc<Mutex<Vec<u8>>>,
    JoinHandle<()>,
)
where
    R: Read + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    let raw = Arc::new(Mutex::new(Vec::new()));
    let raw_for_thread = Arc::clone(&raw);

    let handle = thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    append_shared(&raw_for_thread, &line);
                    let _ = sender.send(line);
                }
                Err(_) => break,
            }
        }
    });

    (receiver, raw, handle)
}

fn spawn_stderr_reader<R>(mut reader: R) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>)
where
    R: Read + Send + 'static,
{
    let raw = Arc::new(Mutex::new(Vec::new()));
    let raw_for_thread = Arc::clone(&raw);

    let handle = thread::spawn(move || {
        let mut chunk = [0_u8; READ_CHUNK];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => append_shared(&raw_for_thread, &chunk[..read]),
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    (raw, handle)
}

pub struct ChildProcess {
    child: Option<Child>,
    pid: u32,
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<Vec<u8>>,
    stdout_raw: Arc<Mutex<Vec<u8>>>,
    stderr_raw: Arc<Mutex<Vec<u8>>>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stdout_seen: Vec<Vec<u8>>,
    exit_status: Option<ExitStatus>,
}

impl ChildProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn write_stdin(&mut self, data: &[u8]) -> io::Result<()> {
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            io::Error::new(
                ErrorKind::BrokenPipe,
                "stdin was not piped for this process",
            )
        })?;
        stdin.write_all(data)?;
        stdin.flush()
    }

    pub fn close_stdin(&mut self) {
        let _ = self.stdin.take();
    }

    pub fn stdout_bytes(&self) -> Vec<u8> {
        snapshot_shared(&self.stdout_raw)
    }

    pub fn stderr_bytes(&self) -> Vec<u8> {
        snapshot_shared(&self.stderr_raw)
    }

    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout_bytes()).into_owned()
    }

    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr_bytes()).into_owned()
    }

    pub fn stdout_seen_lines(&self) -> &[Vec<u8>] {
        &self.stdout_seen
    }

    pub fn wait_for_stdout_line(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        let deadline = Deadline::after(timeout);
        self.wait_for_stdout_line_until(deadline)
    }

    pub fn wait_for_stdout_line_until(&mut self, deadline: Deadline) -> io::Result<Vec<u8>> {
        let remaining = deadline.check("waiting for a stdout line")?;
        match self.stdout_rx.recv_timeout(remaining) {
            Ok(line) => {
                self.stdout_seen.push(line.clone());
                Ok(line)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let stderr = self.stderr_string();
                Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timed out waiting for stdout line; stderr: {stderr}"),
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let stderr = self.stderr_string();
                Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("stdout closed before a line was produced; stderr: {stderr}"),
                ))
            }
        }
    }

    pub fn try_wait_stdout_line(&mut self, wait: Duration) -> io::Result<Option<Vec<u8>>> {
        match self.stdout_rx.recv_timeout(wait) {
            Ok(line) => {
                self.stdout_seen.push(line.clone());
                Ok(Some(line))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let stderr = self.stderr_string();
                Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("stdout closed; stderr: {stderr}"),
                ))
            }
        }
    }

    pub fn wait_for_stderr_contains(
        &mut self,
        needle: &str,
        timeout: Duration,
    ) -> io::Result<String> {
        let deadline = Deadline::after(timeout);
        loop {
            let text = self.stderr_string();
            if text.contains(needle) {
                return Ok(text);
            }

            if let Some(status) = self.poll_status()? {
                let text = self.stderr_string();
                if text.contains(needle) {
                    return Ok(text);
                }
                return Err(io::Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "stderr did not contain {needle:?} before exit with {status}: {text}"
                    ),
                ));
            }

            if deadline.is_expired() {
                let text = self.stderr_string();
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timed out waiting for stderr to contain {needle:?}: {text}"),
                ));
            }

            thread::sleep(deadline.remaining().min(POLL_INTERVAL));
        }
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        let deadline = Deadline::after(timeout);
        self.wait_for_exit_until(deadline)
    }

    pub fn wait_for_exit_until(&mut self, deadline: Deadline) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.refresh_status()? {
                return Ok(status);
            }
            if deadline.is_expired() {
                let pid = self.pid;
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("process {pid} did not exit before the deadline"),
                ));
            }
            thread::sleep(deadline.remaining().min(POLL_INTERVAL));
        }
    }

    pub fn poll_status(&mut self) -> io::Result<Option<ExitStatus>> {
        self.refresh_status()
    }

    pub fn kill(&mut self) {
        let _ = self.stdin.take();
        if self.exit_status.is_none() {
            if let Some(child) = self.child.as_mut() {
                let _ = child.kill();
            }
            let _ = self.wait_for_exit(STOP_TIMEOUT);
        } else {
            self.join_readers();
        }
    }

    pub fn send_sigint(&self) -> io::Result<()> {
        send_signal(self.pid, SIGNAL_INT)
    }

    pub fn send_sigterm(&self) -> io::Result<()> {
        send_signal(self.pid, SIGNAL_TERM)
    }

    fn refresh_status(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.exit_status {
            return Ok(Some(status));
        }

        let status = match self.child.as_mut() {
            Some(child) => child.try_wait()?,
            None => None,
        };

        if let Some(status) = status {
            self.exit_status = Some(status);
            self.join_readers();
            return Ok(Some(status));
        }

        Ok(None)
    }

    fn join_readers(&mut self) {
        if let Some(handle) = self.stdout_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        let _ = self.stdin.take();

        if self.exit_status.is_none() {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        } else {
            let _ = self.child.take();
        }

        self.join_readers();
    }
}

pub fn spawn_process<I, S>(args: I, pipe_stdin: bool) -> io::Result<ChildProcess>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(binary_path());
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if pipe_stdin {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }

    let mut child = command.spawn()?;
    let pid = child.id();

    let stdin = if pipe_stdin {
        child.stdin.take()
    } else {
        None
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (stdin, stdout, stderr) = match (stdin, stdout, stderr) {
        (stdin, Some(stdout), Some(stderr)) if !pipe_stdin || stdin.is_some() => {
            (stdin, stdout, stderr)
        }
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("failed to capture child standard streams"));
        }
    };

    let (stdout_rx, stdout_raw, stdout_reader) = spawn_stdout_reader(stdout);
    let (stderr_raw, stderr_reader) = spawn_stderr_reader(stderr);

    Ok(ChildProcess {
        child: Some(child),
        pid,
        stdin,
        stdout_rx,
        stdout_raw,
        stderr_raw,
        stdout_reader: Some(stdout_reader),
        stderr_reader: Some(stderr_reader),
        stdout_seen: Vec::new(),
        exit_status: None,
    })
}

pub fn spawn_raw<I, S>(args: I) -> io::Result<ChildProcess>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    spawn_process(args, false)
}

pub fn spawn_raw_with_stdin<I, S>(args: I) -> io::Result<ChildProcess>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    spawn_process(args, true)
}

#[cfg(unix)]
pub fn send_signal(pid: u32, signal: i32) -> io::Result<()> {
    let pid = i32::try_from(pid).map_err(|_| {
        io::Error::new(ErrorKind::InvalidInput, "process id is out of range")
    })?;

    loop {
        // SAFETY: Calling POSIX kill with a validated pid and signal number.
        let result = unsafe { kill(pid, signal) };
        if result == 0 {
            return Ok(());
        }

        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(not(unix))]
pub fn send_signal(_pid: u32, _signal: i32) -> io::Result<()> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "POSIX signals are not available on this platform",
    ))
}

#[derive(Debug)]
pub struct CommandOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    pub fn stdout_utf8(&self) -> io::Result<&str> {
        std::str::from_utf8(&self.stdout).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("stdout is not valid UTF-8: {err}"),
            )
        })
    }

    pub fn stderr_utf8(&self) -> io::Result<&str> {
        std::str::from_utf8(&self.stderr).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("stderr is not valid UTF-8: {err}"),
            )
        })
    }
}

pub fn run_command<I, S>(
    args: I,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut process = spawn_process(args, stdin_data.is_some())?;

    if let Some(data) = stdin_data {
        if let Err(err) = process.write_stdin(data) {
            process.close_stdin();
            let _ = process.wait_for_exit(Duration::from_millis(200));
            let stderr = process.stderr_string();
            return Err(io::Error::new(
                err.kind(),
                format!("failed to write stdin: {err}; stderr: {stderr}"),
            ));
        }
        process.close_stdin();
    }

    let status = match process.wait_for_exit(timeout) {
        Ok(status) => status,
        Err(err) => {
            process.kill();
            let stderr = process.stderr_string();
            return Err(io::Error::new(
                err.kind(),
                format!("command did not complete: {err}; stderr: {stderr}"),
            ));
        }
    };

    let stdout = process.stdout_bytes();
    let stderr = process.stderr_bytes();
    Ok(CommandOutput {
        status,
        stdout,
        stderr,
    })
}

pub fn run_mockharbor<I, S>(args: I) -> io::Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(args, None, COMMAND_TIMEOUT)
}

pub fn run_mockharbor_with_stdin<I, S>(args: I, stdin_data: &[u8]) -> io::Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_command(args, Some(stdin_data), COMMAND_TIMEOUT)
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|entry| entry.0.eq_ignore_ascii_case(name))
            .map(|entry| entry.1.as_str())
    }

    pub fn header_values<'a>(&'a self, name: &str) -> Vec<&'a str> {
        self.headers
            .iter()
            .filter(|entry| entry.0.eq_ignore_ascii_case(name))
            .map(|entry| entry.1.as_str())
            .collect()
    }

    pub fn body_text(&self) -> io::Result<String> {
        let text = std::str::from_utf8(&self.body).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("response body is not valid UTF-8: {err}"),
            )
        })?;
        Ok(text.to_owned())
    }

    pub fn body_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> io::Result<Value> {
        serde_json::from_slice(&self.body).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("response body is not valid JSON: {err}"),
            )
        })
    }
}

fn header_present(headers: &[(&str, &str)], name: &str) -> bool {
    headers
        .iter()
        .any(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
}

fn build_http_request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut request = Vec::new();
    request.extend_from_slice(method.as_bytes());
    request.push(b' ');
    request.extend_from_slice(target.as_bytes());
    request.extend_from_slice(b" HTTP/1.1\r\n");

    if !header_present(headers, "Host") {
        let host = addr.to_string();
        request.extend_from_slice(b"Host: ");
        request.extend_from_slice(host.as_bytes());
        request.extend_from_slice(b"\r\n");
    }

    for (name, value) in headers {
        request.extend_from_slice(name.as_bytes());
        request.extend_from_slice(b": ");
        request.extend_from_slice(value.as_bytes());
        request.extend_from_slice(b"\r\n");
    }

    if !body.is_empty()
        && !header_present(headers, "Content-Length")
        && !header_present(headers, "Transfer-Encoding")
    {
        let length = body.len().to_string();
        request.extend_from_slice(b"Content-Length: ");
        request.extend_from_slice(length.as_bytes());
        request.extend_from_slice(b"\r\n");
    }

    if !header_present(headers, "Connection") {
        request.extend_from_slice(b"Connection: close\r\n");
    }

    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(body);
    request
}

pub fn http_request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<HttpResponse> {
    http_request_timeout(
        addr,
        method,
        target,
        headers,
        body,
        DEFAULT_HTTP_TIMEOUT,
    )
}

pub fn http_request_timeout(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> io::Result<HttpResponse> {
    let request = build_http_request(addr, method, target, headers, body);
    send_request_bytes(addr, &request, method == "HEAD", timeout, false)
}

pub fn send_raw(addr: SocketAddr, raw: &[u8]) -> io::Result<HttpResponse> {
    send_raw_timeout(addr, raw, DEFAULT_HTTP_TIMEOUT)
}

pub fn send_raw_timeout(
    addr: SocketAddr,
    raw: &[u8],
    timeout: Duration,
) -> io::Result<HttpResponse> {
    let is_head = raw.starts_with(b"HEAD ");
    send_request_bytes(addr, raw, is_head, timeout, true)
}

fn send_request_bytes(
    addr: SocketAddr,
    request: &[u8],
    is_head: bool,
    timeout: Duration,
    shutdown_write: bool,
) -> io::Result<HttpResponse> {
    let deadline = Deadline::after(timeout);
    let mut stream = connect_tcp(addr, &deadline)?;

    let mut deferred_write_error = None;
    if let Err(err) = write_all_deadline(&mut stream, request, &deadline) {
        if is_connection_closed_error(&err) {
            deferred_write_error = Some(err);
        } else {
            return Err(err);
        }
    }

    if shutdown_write {
        let _ = stream.shutdown(Shutdown::Write);
    }

    match read_http_response(&mut stream, is_head, &deadline) {
        Ok(response) => Ok(response),
        Err(read_err) => {
            if let Some(write_err) = deferred_write_error {
                Err(io::Error::new(
                    write_err.kind(),
                    format!(
                        "request write failed: {write_err}; response read failed: {read_err}"
                    ),
                ))
            } else {
                Err(read_err)
            }
        }
    }
}

fn connect_tcp(addr: SocketAddr, deadline: &Deadline) -> io::Result<TcpStream> {
    let remaining = deadline.check("connecting")?;
    TcpStream::connect_timeout(&addr, remaining).map_err(|err| {
        if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
            io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out connecting to {addr}"),
            )
        } else {
            err
        }
    })
}

fn write_all_deadline(
    stream: &mut TcpStream,
    mut data: &[u8],
    deadline: &Deadline,
) -> io::Result<()> {
    while !data.is_empty() {
        let remaining = deadline.check("writing request")?;
        stream.set_write_timeout(Some(remaining.max(Duration::from_millis(1))))?;

        match stream.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write request bytes",
                ));
            }
            Ok(written) => data = &data[written..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "timed out writing request",
                ));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn is_connection_closed_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
    )
}

struct ConnReader<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    pos: usize,
    deadline: Deadline,
}

impl<'a> ConnReader<'a> {
    fn new(stream: &'a mut TcpStream, deadline: Deadline) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            pos: 0,
            deadline,
        }
    }

    fn fill(&mut self) -> io::Result<usize> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }

        let mut chunk = [0_u8; READ_CHUNK];
        let read = loop {
            let remaining = self.deadline.check("reading response")?;
            self.stream
                .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;

            match self.stream.read(&mut chunk) {
                Ok(read) => break read,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "timed out reading response",
                    ));
                }
                Err(err) => return Err(err),
            }
        };

        if read > 0 {
            self.buf.extend_from_slice(&chunk[..read]);
        }
        Ok(read)
    }

    fn read_line(&mut self, max_len: usize) -> io::Result<Vec<u8>> {
        loop {
            let start = self.pos;
            if let Some(relative) = self.buf[start..].iter().position(|byte| *byte == b'\n') {
                let end = start + relative;
                let mut line = self.buf[start..end].to_vec();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.pos = end + 1;
                if line.len() > max_len {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("HTTP line exceeded {max_len} bytes"),
                    ));
                }
                return Ok(line);
            }

            if self.buf.len() - self.pos > max_len {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("HTTP line exceeded {max_len} bytes"),
                ));
            }

            if self.fill()? == 0 {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "connection closed before the end of an HTTP line",
                ));
            }
        }
    }

    fn read_exact_into(&mut self, len: usize, output: &mut Vec<u8>) -> io::Result<()> {
        let total = output.len().checked_add(len).ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "response body length overflow")
        })?;
        if total > MAX_RESPONSE_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "response body exceeds client limit",
            ));
        }

        let mut remaining = len;
        while remaining > 0 {
            let available = self.buf.len() - self.pos;
            if available == 0 {
                if self.fill()? == 0 {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "connection closed before the response body was complete",
                    ));
                }
                continue;
            }

            let take = available.min(remaining);
            let start = self.pos;
            let end = start + take;
            output.extend_from_slice(&self.buf[start..end]);
            self.pos = end;
            remaining -= take;
        }
        Ok(())
    }

    fn read_to_end(&mut self, output: &mut Vec<u8>) -> io::Result<()> {
        loop {
            let available = self.buf.len() - self.pos;
            if available > 0 {
                let total = output.len().checked_add(available).ok_or_else(|| {
                    io::Error::new(ErrorKind::InvalidData, "response body length overflow")
                })?;
                if total > MAX_RESPONSE_BYTES {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "response body exceeds client limit",
                    ));
                }

                let start = self.pos;
                let end = self.buf.len();
                output.extend_from_slice(&self.buf[start..end]);
                self.pos = end;
                continue;
            }

            if self.fill()? == 0 {
                return Ok(());
            }
        }
    }
}

struct ResponseHead {
    version: String,
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
}

fn read_http_response(
    stream: &mut TcpStream,
    is_head: bool,
    deadline: &Deadline,
) -> io::Result<HttpResponse> {
    let mut reader = ConnReader::new(stream, *deadline);

    let head = loop {
        let candidate = read_response_head(&mut reader)?;
        if (100..200).contains(&candidate.status) && candidate.status != 101 {
            continue;
        }
        break candidate;
    };

    let bodyless = is_head
        || (100..200).contains(&head.status)
        || matches!(head.status, 204 | 304);

    let mut body = Vec::new();
    if !bodyless {
        if has_chunked_encoding(&head.headers) {
            body = read_chunked_body(&mut reader)?;
        } else if let Some(length) = parse_content_length(&head.headers)? {
            reader.read_exact_into(length, &mut body)?;
        } else {
            reader.read_to_end(&mut body)?;
        }
    }

    Ok(HttpResponse {
        version: head.version,
        status: head.status,
        reason: head.reason,
        headers: head.headers,
        body,
    })
}

fn read_response_head(reader: &mut ConnReader<'_>) -> io::Result<ResponseHead> {
    let status_line = reader.read_line(MAX_HEADER_BYTES)?;
    let status_text = String::from_utf8_lossy(&status_line);
    let mut parts = status_text.splitn(3, ' ');

    let version = parts.next().unwrap_or_default().to_owned();
    let code = parts
        .next()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "malformed HTTP status line"))?;
    let reason = parts.next().unwrap_or_default().to_owned();

    if !version.starts_with("HTTP/") {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "response does not start with an HTTP version",
        ));
    }

    let status = code.parse::<u16>().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid HTTP status code '{code}': {err}"),
        )
    })?;

    let mut used = status_line.len().saturating_add(2);
    if used > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "response headers exceed client limit",
        ));
    }

    let mut headers = Vec::new();
    loop {
        let line = reader.read_line(MAX_HEADER_BYTES)?;
        if line.is_empty() {
            break;
        }

        used = used.saturating_add(line.len()).saturating_add(2);
        if used > MAX_HEADER_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "response headers exceed client limit",
            ));
        }

        let line_text = String::from_utf8_lossy(&line);
        let (raw_name, raw_value) = line_text.split_once(':').ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "malformed HTTP response header",
            )
        })?;
        let name = raw_name.trim();
        if name.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "empty HTTP response header name",
            ));
        }

        headers.push((name.to_owned(), raw_value.trim().to_owned()));
    }

    Ok(ResponseHead {
        version,
        status,
        reason,
        headers,
    })
}

fn has_chunked_encoding(headers: &[(String, String)]) -> bool {
    headers.iter().any(|entry| {
        entry.0.eq_ignore_ascii_case("transfer-encoding")
            && entry
                .1
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
    })
}

fn parse_content_length(headers: &[(String, String)]) -> io::Result<Option<usize>> {
    let mut length = None;

    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }

        let text = value.trim();
        let parsed = text.parse::<u64>().map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid Content-Length '{text}': {err}"),
            )
        })?;
        let parsed = usize::try_from(parsed).map_err(|_| {
            io::Error::new(ErrorKind::InvalidData, "Content-Length is too large")
        })?;

        if parsed > MAX_RESPONSE_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Content-Length exceeds client limit",
            ));
        }

        match length {
            Some(existing) if existing != parsed => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "conflicting Content-Length headers",
                ));
            }
            Some(_) => {}
            None => length = Some(parsed),
        }
    }

    Ok(length)
}

fn read_chunked_body(reader: &mut ConnReader<'_>) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();

    loop {
        let size_line = reader.read_line(16 * 1024)?;
        let size_part = size_line
            .split(|byte| *byte == b';')
            .next()
            .unwrap_or(&[]);
        let size_text = std::str::from_utf8(size_part)
            .map_err(|err| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("chunk size is not valid ASCII: {err}"),
                )
            })?
            .trim();

        if size_text.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "empty chunk size",
            ));
        }

        let size = usize::from_str_radix(size_text, 16).map_err(|err| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("invalid chunk size '{size_text}': {err}"),
            )
        })?;

        if size == 0 {
            let mut trailer_bytes = 0_usize;
            loop {
                let trailer = reader.read_line(MAX_HEADER_BYTES)?;
                trailer_bytes = trailer_bytes
                    .saturating_add(trailer.len())
                    .saturating_add(2);
                if trailer_bytes > MAX_HEADER_BYTES {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "chunked trailers exceed client limit",
                    ));
                }
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }

        let new_len = body.len().checked_add(size).ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "chunked body length overflow")
        })?;
        if new_len > MAX_RESPONSE_BYTES {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "chunked body exceeds client limit",
            ));
        }

        reader.read_exact_into(size, &mut body)?;
        let terminator = reader.read_line(16)?;
        if !terminator.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid chunk terminator",
            ));
        }
    }

    Ok(body)
}

pub struct TestServer {
    process: ChildProcess,
    connect_addr: SocketAddr,
    bound_addr: SocketAddr,
    base_url: String,
    startup_line: String,
    startup_line_raw: Vec<u8>,
}

impl TestServer {
    pub fn addr(&self) -> SocketAddr {
        self.connect_addr
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn port(&self) -> u16 {
        self.connect_addr.port()
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn startup_line(&self) -> &str {
        &self.startup_line
    }

    pub fn startup_line_raw(&self) -> &[u8] {
        &self.startup_line_raw
    }

    pub fn process(&self) -> &ChildProcess {
        &self.process
    }

    pub fn process_mut(&mut self) -> &mut ChildProcess {
        &mut self.process
    }

    pub fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<HttpResponse> {
        self.request_timeout(
            method,
            target,
            headers,
            body,
            DEFAULT_HTTP_TIMEOUT,
        )
    }

    pub fn request_timeout(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
    ) -> io::Result<HttpResponse> {
        http_request_timeout(
            self.connect_addr,
            method,
            target,
            headers,
            body,
            timeout,
        )
    }

    pub fn get(&self, target: &str) -> io::Result<HttpResponse> {
        self.request("GET", target, &[], &[])
    }

    pub fn get_value(&self, target: &str) -> io::Result<Value> {
        self.get(target)?.json()
    }

    pub fn head(&self, target: &str) -> io::Result<HttpResponse> {
        self.request("HEAD", target, &[], &[])
    }

    pub fn options(&self, target: &str) -> io::Result<HttpResponse> {
        self.request("OPTIONS", target, &[], &[])
    }

    pub fn delete(&self, target: &str) -> io::Result<HttpResponse> {
        self.request("DELETE", target, &[], &[])
    }

    pub fn post(
        &self,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<HttpResponse> {
        self.request("POST", target, headers, body)
    }

    pub fn put(
        &self,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<HttpResponse> {
        self.request("PUT", target, headers, body)
    }

    pub fn patch(
        &self,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<HttpResponse> {
        self.request("PATCH", target, headers, body)
    }

    pub fn post_json(&self, target: &str, json: &str) -> io::Result<HttpResponse> {
        self.post(
            target,
            &[("Content-Type", "application/json")],
            json.as_bytes(),
        )
    }

    pub fn put_json(&self, target: &str, json: &str) -> io::Result<HttpResponse> {
        self.put(
            target,
            &[("Content-Type", "application/json")],
            json.as_bytes(),
        )
    }

    pub fn patch_json(&self, target: &str, json: &str) -> io::Result<HttpResponse> {
        self.patch(
            target,
            &[("Content-Type", "application/json")],
            json.as_bytes(),
        )
    }

    pub fn raw(&self, raw: &[u8]) -> io::Result<HttpResponse> {
        self.raw_timeout(raw, DEFAULT_HTTP_TIMEOUT)
    }

    pub fn raw_timeout(
        &self,
        raw: &[u8],
        timeout: Duration,
    ) -> io::Result<HttpResponse> {
        send_raw_timeout(self.connect_addr, raw, timeout)
    }

    pub fn send_sigint(&self) -> io::Result<()> {
        self.process.send_sigint()
    }

    pub fn send_sigterm(&self) -> io::Result<()> {
        self.process.send_sigterm()
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        self.process.wait_for_exit(timeout)
    }

    pub fn wait_for_exit_until(&mut self, deadline: Deadline) -> io::Result<ExitStatus> {
        self.process.wait_for_exit_until(deadline)
    }

    pub fn wait_for_shutdown(&mut self) -> io::Result<ExitStatus> {
        self.wait_for_exit(STOP_TIMEOUT)
    }

    pub fn kill(&mut self) {
        self.process.kill();
    }

    pub fn stderr_string(&self) -> String {
        self.process.stderr_string()
    }

    pub fn wait_for_stderr_contains(
        &mut self,
        needle: &str,
        timeout: Duration,
    ) -> io::Result<String> {
        self.process.wait_for_stderr_contains(needle, timeout)
    }
}

pub fn start_server(db_path: impl AsRef<Path>) -> io::Result<TestServer> {
    start_server_with_args(db_path, std::iter::empty::<&str>())
}

pub fn start_server_with_args<I, S>(
    db_path: impl AsRef<Path>,
    extra_args: I,
) -> io::Result<TestServer>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let final_arg = db_path.as_ref().as_os_str().to_os_string();
    let args = build_command_args(extra_args, final_arg);
    let process = spawn_process(args, false)?;
    finish_starting(process, STARTUP_TIMEOUT)
}

pub fn start_stdin_server(json: &str) -> io::Result<TestServer> {
    start_stdin_server_with_args(json, std::iter::empty::<&str>())
}

pub fn start_stdin_server_with_args<I, S>(
    json: &str,
    extra_args: I,
) -> io::Result<TestServer>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args = build_command_args(extra_args, OsString::from("-"));
    let mut process = spawn_process(args, true)?;

    if let Err(err) = process.write_stdin(json.as_bytes()) {
        process.close_stdin();
        let _ = process.wait_for_exit(Duration::from_millis(200));
        let stderr = process.stderr_string();
        return Err(io::Error::new(
            err.kind(),
            format!("failed to write stdin: {err}; stderr: {stderr}"),
        ));
    }
    process.close_stdin();

    finish_starting(process, STARTUP_TIMEOUT)
}

fn build_command_args<I, S>(extra_args: I, final_arg: OsString) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut args: Vec<OsString> = extra_args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect();

    let has_port = args.iter().any(|arg| {
        let text = arg.to_string_lossy();
        text == "--port" || text.starts_with("--port=")
    });

    if !has_port {
        args.push(OsString::from("--port"));
        args.push(OsString::from("0"));
    }

    args.push(final_arg);
    args
}

fn finish_starting(mut process: ChildProcess, timeout: Duration) -> io::Result<TestServer> {
    let deadline = Deadline::after(timeout);
    let raw = match process.wait_for_stdout_line_until(deadline) {
        Ok(raw) => raw,
        Err(err) => {
            let _ = process.poll_status();
            let stderr = process.stderr_string();
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "server did not announce listening: {err}; stderr: {stderr}"
                ),
            ));
        }
    };

    if !raw.ends_with(b"\n") {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "listening announcement was not newline-terminated",
        ));
    }

    let text = std::str::from_utf8(&raw).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("stdout is not valid UTF-8: {err}"),
        )
    })?;
    let bound_addr = parse_listening_line(text)?;
    let connect_addr = normalize_connect_addr(bound_addr);
    let base_url = format!("http://{bound_addr}");
    let startup_line = text
        .trim_end_matches(|ch| ch == '\r' || ch == '\n')
        .to_owned();

    if let Some(status) = process.poll_status()? {
        let stderr = process.stderr_string();
        return Err(io::Error::other(format!(
            "server exited immediately after startup with {status}; stderr: {stderr}"
        )));
    }

    Ok(TestServer {
        process,
        connect_addr,
        bound_addr,
        base_url,
        startup_line,
        startup_line_raw: raw,
    })
}
