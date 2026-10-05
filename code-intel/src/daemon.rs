// SPDX-FileCopyrightText: 2026 Tyrone Ross, Jr <46267523+tyroneross@users.noreply.github.com>
// SPDX-License-Identifier: Apache-2.0

//! Local, blocking daemon for language servers that have expensive cold starts.
//!
//! The wire protocol is one compact JSON request and response per Unix-socket
//! connection. It is intentionally private: clients fall back to direct spawn
//! whenever the socket is absent, stale, or speaks an incompatible protocol.
//! A second request shape, `{"op": "close", "root": ...}`, lets a client release
//! a finished workspace's servers; servers are also reaped when their root is
//! deleted or after the idle timeout.

use crate::lsp::Client;
use crate::query::{self, Kind};
use crate::registry::{self, Server};
use crate::selector::Selector;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Pool only verified expensive servers. Measurements on this machine: ty is
/// 0.21s cold / 0.07s repeat, SourceKit-LSP is 1.51s cold, and rust-analyzer
/// is 9.87s cold / 3.96s repeat. One second excludes ty and admits the latter.
pub const POOL_COLD_START_THRESHOLD: Duration = Duration::from_secs(1);

/// A quiet pooled server is reaped instead of retaining unbounded workspace RSS.
/// Servers are also reaped as soon as their root directory is deleted.
const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(2);
static DAEMON_RUNNING: AtomicBool = AtomicBool::new(true);

/// Package version plus a source fingerprint (see build.rs). The version alone
/// does not change between rebuilds, so it cannot detect a stale daemon.
pub const BUILD_ID: &str = env!("ROSSLABS_LSP_BUILD_ID");
/// Error prefix a daemon returns to a client from a different build, just
/// before it exits so the next `ensure_running` starts the current binary.
const STALE_BUILD: &str = "stale daemon build";

pub fn is_poolable(server: &Server) -> bool {
    server
        .measured_cold_start
        .is_some_and(|cold| cold > POOL_COLD_START_THRESHOLD)
}

pub fn serve() -> Result<(), String> {
    DAEMON_RUNNING.store(true, Ordering::Relaxed);
    install_signal_handlers();
    let path = socket_path();
    let listener = bind_listener(&path)?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut pool = Pool::default();

    while DAEMON_RUNNING.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => handle_connection(stream, &mut pool),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("daemon accept failed: {e}")),
        }
        pool.evict();
    }
    drop(pool); // Client::Drop kills and reaps every server process group.
    let _ = std::fs::remove_file(path);
    Ok(())
}

/// Ensure a daemon is reachable, spawning one if not.
///
/// Long-lived callers (the MCP server) must do this: without a pool, every
/// query spawns and reaps its own language server. Measured on a Rust
/// workspace that is 3.5s per call versus 0.02s against a warm pool — a silent
/// 175x difference depending on whether a daemon happened to be running.
///
/// Best-effort by design. If the spawn fails the caller still works, just
/// cold: correctness never depends on the daemon.
pub fn ensure_running() {
    if UnixStream::connect(socket_path()).is_ok() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let spawned = std::process::Command::new(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if spawned.is_err() {
        return;
    }
    // Wait briefly for the socket to appear so the first query is not cold.
    for _ in 0..40 {
        if UnixStream::connect(socket_path()).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Attempt one daemon query. `None` means no usable daemon, so callers must
/// spawn directly. A returned daemon query error is a real query error.
pub fn try_run(
    kind: Kind,
    file: &str,
    sel: &Selector,
    root: &str,
    command: &str,
    raw: bool,
) -> Result<Option<Value>, String> {
    let mut stream = match UnixStream::connect(socket_path()) {
        Ok(stream) => stream,
        Err(_) => return Ok(None),
    };
    if stream.set_read_timeout(Some(SOCKET_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(SOCKET_TIMEOUT)).is_err()
    {
        return Ok(None);
    }
    // The selector travels whole. Resolving it client-side would need a
    // language server here, which is exactly what the daemon exists to avoid.
    let (line, col, symbol) = match sel {
        Selector::Position { line, col } => (*line, *col, Value::Null),
        Selector::Symbol { path } => (0, 0, json!(path)),
        Selector::Whole => (1, 1, Value::Null),
    };
    let request = json!({
        "kind": kind.name(), "file": file, "line": line, "column": col,
        "symbol": symbol, "root": root, "command": command, "raw": raw,
        // A daemon built from an older binary answers with that binary's
        // behaviour, silently. Two stale daemons served pre-compaction output
        // here and the only symptom was a token count. Version-gate instead.
        "protocol": env!("CARGO_PKG_VERSION"),
        "build": BUILD_ID,
    });
    if write_frame(&mut stream, &request).is_err() {
        return Ok(None);
    }
    let response = match read_frame(stream) {
        Ok(response) => response,
        Err(_) => return Ok(None),
    };
    if response.get("ok") == Some(&Value::Bool(true)) {
        return response
            .get("result")
            .cloned()
            .map(Some)
            .ok_or_else(|| "daemon returned a successful response without a result".to_string());
    }
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        if error.starts_with(STALE_BUILD) {
            // The old daemon is exiting. Answer this query directly and start
            // a daemon from the current binary for the next one.
            replace_stale_daemon();
            return Ok(None);
        }
        return Err(error.to_string());
    }
    Ok(None)
}

/// Tell a running daemon a workspace is finished so its servers stop now rather
/// than at the idle timeout. Never spawns a daemon: no socket means nothing to
/// close.
pub fn close_workspace(root: &str) -> Result<Value, String> {
    let mut abs = PathBuf::from(root);
    if abs.is_relative() {
        abs = std::env::current_dir()
            .map_err(|e| format!("cannot resolve current directory: {e}"))?
            .join(abs);
    }
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return Ok(json!({"daemon": false, "closed": 0}));
    };
    stream
        .set_read_timeout(Some(SOCKET_TIMEOUT))
        .and_then(|_| stream.set_write_timeout(Some(SOCKET_TIMEOUT)))
        .map_err(|e| e.to_string())?;
    write_frame(
        &mut stream,
        &json!({"op": "close", "root": abs.to_string_lossy()}),
    )?;
    let response = read_frame(stream)?;
    if response.get("ok") == Some(&Value::Bool(true)) {
        let closed = response["result"]["closed"].as_u64().unwrap_or(0);
        return Ok(json!({"daemon": true, "closed": closed}));
    }
    Err(response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("daemon close failed")
        .to_string())
}

fn replace_stale_daemon() {
    for _ in 0..40 {
        if UnixStream::connect(socket_path()).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    ensure_running();
}

fn socket_path() -> PathBuf {
    std::env::var_os("ROSSLABS_LSP_SOCKET")
        .or_else(|| std::env::var_os("CODE_INTEL_SOCKET"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("code-intel-{}.sock", unsafe { libc::getuid() }))
        })
}

fn bind_listener(path: &PathBuf) -> Result<UnixListener, String> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(format!("daemon already running at {}", path.display()));
        }
        std::fs::remove_file(path)
            .map_err(|e| format!("cannot remove stale socket {}: {e}", path.display()))?;
    }
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("cannot bind socket {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict socket {}: {e}", path.display()))?;
    Ok(listener)
}

fn handle_connection(stream: UnixStream, pool: &mut Pool) {
    let response = match stream.try_clone() {
        Ok(input) => match read_frame(input) {
            Ok(request) if request.get("op").and_then(Value::as_str).is_some() => {
                let op = request["op"].as_str().unwrap_or_default();
                handle_op(&request, op, pool)
                    .map(|result| json!({"ok": true, "result": result}))
                    .unwrap_or_else(|error| json!({"ok": false, "error": error}))
            }
            Ok(request) => match request_to_query(&request) {
                Ok((kind, file, sel, raw, root, command)) => pool
                    .run(kind, &file, &sel, &root, &command, raw)
                    .map(|result| json!({"ok": true, "result": result}))
                    .unwrap_or_else(|error| json!({"ok": false, "error": error})),
                Err(error) => {
                    if error.starts_with(STALE_BUILD) {
                        // Stop after replying: this process runs outdated code.
                        DAEMON_RUNNING.store(false, Ordering::Relaxed);
                    }
                    json!({"ok": false, "error": error})
                }
            },
            Err(error) => json!({"ok": false, "error": error}),
        },
        Err(error) => json!({"ok": false, "error": error.to_string()}),
    };
    let mut stream = stream;
    let _ = write_frame(&mut stream, &response);
}

fn request_to_query(
    request: &Value,
) -> Result<(Kind, String, Selector, bool, String, String), String> {
    let field = |name: &str| {
        request
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("daemon request missing '{name}'"))
    };
    let kind = Kind::parse(field("kind")?).ok_or("daemon request has unknown query kind")?;
    let line = request
        .get("line")
        .and_then(Value::as_u64)
        .ok_or("daemon request missing 'line'")? as usize;
    let col = request
        .get("column")
        .and_then(Value::as_u64)
        .ok_or("daemon request missing 'column'")? as usize;
    let sel = match request.get("symbol").and_then(Value::as_array) {
        Some(parts) => Selector::Symbol {
            path: parts
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        },
        None if line > 0 && col > 0 => Selector::Position { line, col },
        None => Selector::Whole,
    };
    let raw = request.get("raw").and_then(Value::as_bool).unwrap_or(false);
    let peer = request
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("");
    if peer != env!("CARGO_PKG_VERSION") {
        return Err(format!(
            "daemon is version {} but the client is {peer}; restart the daemon",
            env!("CARGO_PKG_VERSION")
        ));
    }
    // Same version, different sources: a rebuilt client reached a daemon still
    // running the previous binary. Clients that predate the field send none;
    // serving them avoids a restart loop while old sessions drain.
    if let Some(build) = request.get("build").and_then(Value::as_str) {
        if build != BUILD_ID {
            return Err(format!(
                "{STALE_BUILD}: daemon is {BUILD_ID}, client is {build}"
            ));
        }
    }
    Ok((
        kind,
        field("file")?.to_string(),
        sel,
        raw,
        field("root")?.to_string(),
        field("command")?.to_string(),
    ))
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct PoolKey {
    root: String,
    command: String,
}

struct Entry {
    client: Client,
    last_used: Instant,
}

#[derive(Default)]
struct Pool {
    entries: HashMap<PoolKey, Entry>,
}

impl Pool {
    fn run(
        &mut self,
        kind: Kind,
        file: &str,
        sel: &Selector,
        root: &str,
        command: &str,
        raw: bool,
    ) -> Result<Value, String> {
        let server = registry::by_command(command).ok_or("daemon request has unknown server")?;
        if !is_poolable(server) {
            return Err(format!("{} is not eligible for pooling", server.command));
        }
        let key = PoolKey {
            root: root.to_string(),
            command: command.to_string(),
        };
        if !self.entries.contains_key(&key) {
            let client = Client::start_pooled(server, root)?;
            self.entries.insert(
                key.clone(),
                Entry {
                    client,
                    last_used: Instant::now(),
                },
            );
        }
        let result = {
            let entry = self.entries.get_mut(&key).expect("entry inserted above");
            let result =
                query::run_with_client(kind, file, sel, root, server, &mut entry.client, raw);
            if result.is_ok() {
                entry.last_used = Instant::now();
            }
            result
        };
        if result.is_err() {
            self.entries.remove(&key);
        }
        result
    }

    /// Drop idle servers and servers whose workspace no longer exists.
    fn evict(&mut self) {
        let now = Instant::now();
        self.entries
            .retain(|key, entry| !should_evict(&key.root, entry.last_used, now));
    }

    /// Drop every server rooted at `root` or below it; returns how many.
    fn close(&mut self, root: &str) -> usize {
        let mut targets = vec![root.trim_end_matches('/').to_string()];
        if let Ok(real) = std::fs::canonicalize(root) {
            let real = real.to_string_lossy().into_owned();
            if !targets.contains(&real) {
                targets.push(real);
            }
        }
        let before = self.entries.len();
        self.entries
            .retain(|key, _| !root_matches(&key.root, &targets));
        before - self.entries.len()
    }
}

/// A deleted workspace (e.g. a test tempdir) leaves its server running with a
/// dead cwd, so a missing root evicts just like idleness does.
fn should_evict(root: &str, last_used: Instant, now: Instant) -> bool {
    now.duration_since(last_used) >= SERVER_IDLE_TIMEOUT || !Path::new(root).is_dir()
}

/// Nested workspaces match too: closing a parent closes its children. The
/// `/` separator keeps `/a/b` from matching the sibling `/a/bc`.
fn root_matches(entry_root: &str, targets: &[String]) -> bool {
    targets.iter().any(|target| {
        entry_root == target
            || entry_root
                .strip_prefix(target.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Non-query daemon operations. They bypass version gating: closing is safe for
/// any build, and the daemon holding a leaked server may predate this one.
fn handle_op(request: &Value, op: &str, pool: &mut Pool) -> Result<Value, String> {
    match op {
        "close" => {
            let root = request
                .get("root")
                .and_then(Value::as_str)
                .ok_or("daemon close request missing 'root'")?;
            // Closing "/" or "" would drop every pooled server, never intended.
            if root.trim_end_matches('/').is_empty() {
                return Err("daemon close request needs a non-root 'root'".to_string());
            }
            Ok(json!({"closed": pool.close(root)}))
        }
        other => Err(format!("unknown daemon op '{other}'")),
    }
}

fn write_frame(stream: &mut UnixStream, frame: &Value) -> Result<(), String> {
    let encoded = serde_json::to_string(frame).map_err(|e| e.to_string())?;
    stream
        .write_all(encoded.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(b"\n").map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())
}

fn read_frame(stream: UnixStream) -> Result<Value, String> {
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.is_empty() {
        return Err("daemon closed the connection".into());
    }
    serde_json::from_str(line.trim_end()).map_err(|e| format!("invalid daemon response: {e}"))
}

extern "C" fn stop_daemon(_signal: i32) {
    DAEMON_RUNNING.store(false, Ordering::Relaxed);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            stop_daemon as *const () as libc::sighandler_t,
        );
        libc::signal(libc::SIGINT, stop_daemon as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, stop_daemon as *const () as libc::sighandler_t);
    }
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Definition => "def",
            Kind::References => "refs",
            Kind::Hover => "hover",
            Kind::Symbols => "symbols",
            Kind::Diagnostics => "diag",
            Kind::Ui => "ui",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_threshold_matches_measured_servers() {
        assert!(!is_poolable(registry::by_command("ty").unwrap()));
        assert!(is_poolable(registry::by_command("sourcekit-lsp").unwrap()));
        assert!(is_poolable(registry::by_command("rust-analyzer").unwrap()));
        assert!(!is_poolable(registry::by_command("clangd").unwrap()));
    }

    #[test]
    fn daemon_request_requires_the_complete_query_shape() {
        assert!(request_to_query(&json!({"kind": "refs"})).is_err());
        let parsed = request_to_query(&json!({
            "kind": "refs", "file": "/tmp/a.rs", "line": 1, "column": 2,
            "root": "/tmp", "command": "rust-analyzer",
            "protocol": env!("CARGO_PKG_VERSION")
        }))
        .unwrap();
        assert_eq!(parsed.0, Kind::References);
        assert_eq!(parsed.2, Selector::Position { line: 1, col: 2 });
        assert!(!parsed.3, "raw defaults off");
    }

    #[test]
    fn a_daemon_from_a_different_build_is_refused_not_trusted() {
        // Two stale daemons once served pre-compaction output and the only
        // symptom was a token count. A mismatch must fail loudly.
        let err = request_to_query(&json!({
            "kind": "refs", "file": "/tmp/a.rs", "line": 1, "column": 2,
            "root": "/tmp", "command": "rust-analyzer", "protocol": "0.0.1-old"
        }))
        .unwrap_err();
        assert!(err.contains("restart the daemon"), "got: {err}");
    }

    #[test]
    fn a_rebuilt_client_marks_the_same_version_daemon_stale() {
        let err = request_to_query(&json!({
            "kind": "refs", "file": "/tmp/a.rs", "line": 1, "column": 2,
            "root": "/tmp", "command": "rust-analyzer",
            "protocol": env!("CARGO_PKG_VERSION"), "build": "0.1.0+0000000000000000"
        }))
        .unwrap_err();
        assert!(err.starts_with(STALE_BUILD), "got: {err}");
    }

    #[test]
    fn matching_or_absent_build_is_served() {
        for build in [Some(BUILD_ID), None] {
            let mut req = json!({
                "kind": "refs", "file": "/tmp/a.rs", "line": 1, "column": 2,
                "root": "/tmp", "command": "rust-analyzer",
                "protocol": env!("CARGO_PKG_VERSION")
            });
            if let Some(b) = build {
                req["build"] = json!(b);
            }
            assert!(request_to_query(&req).is_ok(), "build {build:?}");
        }
    }

    #[test]
    fn eviction_drops_entries_whose_root_is_gone() {
        let now = Instant::now();
        assert!(should_evict(
            "/nonexistent/rosslabs-lsp-test-root",
            now,
            now
        ));
    }

    #[test]
    fn eviction_keeps_fresh_entries_with_a_live_root() {
        let now = Instant::now();
        let root = std::env::temp_dir();
        assert!(!should_evict(root.to_str().unwrap(), now, now));
    }

    #[test]
    fn eviction_drops_idle_entries_even_with_a_live_root() {
        let last_used = Instant::now();
        let now = last_used + SERVER_IDLE_TIMEOUT + Duration::from_secs(1);
        let root = std::env::temp_dir();
        assert!(should_evict(root.to_str().unwrap(), last_used, now));
    }

    #[test]
    fn root_matching_covers_exact_and_nested_but_not_sibling_prefixes() {
        let targets = vec!["/a/b".to_string()];
        assert!(root_matches("/a/b", &targets));
        assert!(root_matches("/a/b/c", &targets));
        assert!(!root_matches("/a/bc", &targets));
        assert!(!root_matches("/a", &targets));
    }

    #[test]
    fn close_request_without_a_usable_root_is_an_error() {
        let mut pool = Pool::default();
        for req in [json!({"op": "close"}), json!({"op": "close", "root": 3})] {
            let err = handle_op(&req, "close", &mut pool).unwrap_err();
            assert!(err.contains("missing 'root'"), "got: {err}");
        }
        for root in ["", "/", "//"] {
            assert!(handle_op(&json!({"root": root}), "close", &mut pool).is_err());
        }
        let err = handle_op(&json!({}), "bogus", &mut pool).unwrap_err();
        assert_eq!(err, "unknown daemon op 'bogus'");
    }

    #[test]
    fn close_on_an_empty_pool_reports_zero() {
        let mut pool = Pool::default();
        let out = handle_op(&json!({"root": "/tmp/none"}), "close", &mut pool).unwrap();
        assert_eq!(out, json!({"closed": 0}));
    }
}
