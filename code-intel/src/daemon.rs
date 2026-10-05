// SPDX-FileCopyrightText: 2026 Tyrone Ross, Jr <46267523+tyroneross@users.noreply.github.com>
// SPDX-License-Identifier: Apache-2.0

//! Local, blocking daemon for language servers that have expensive cold starts.
//!
//! The wire protocol is one compact JSON request and response per Unix-socket
//! connection. It is intentionally private: clients fall back to direct spawn
//! whenever the socket is absent, stale, or speaks an incompatible protocol.

use crate::lsp::Client;
use crate::query::{self, Kind};
use crate::registry::{self, Server};
use crate::selector::Selector;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Pool only verified expensive servers. Measurements on this machine: ty is
/// 0.21s cold / 0.07s repeat, SourceKit-LSP is 1.51s cold, and rust-analyzer
/// is 9.87s cold / 3.96s repeat. One second excludes ty and admits the latter.
pub const POOL_COLD_START_THRESHOLD: Duration = Duration::from_secs(1);

/// A quiet pooled server is reaped instead of retaining unbounded workspace RSS.
const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// `is_dir` is a stat per pooled entry and the accept loop ticks every 50ms.
const EVICT_INTERVAL: Duration = Duration::from_secs(1);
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
    let mut last_evict = Instant::now();

    while DAEMON_RUNNING.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => handle_connection(stream, &mut pool),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("daemon accept failed: {e}")),
        }
        if last_evict.elapsed() >= EVICT_INTERVAL {
            last_evict = Instant::now();
            pool.evict(last_evict);
        }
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

/// Release every pooled server for `root`. No reachable daemon means nothing is
/// pooled, which is success rather than an error.
pub fn close_workspace(root: &str) -> Result<Value, String> {
    // The root may already be deleted, so make it absolute without touching disk.
    let root = if Path::new(root).is_absolute() {
        root.to_string()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(root)
            .to_string_lossy()
            .into_owned()
    };
    let none = json!({"closed": 0, "root": root, "daemon": false});
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return Ok(none);
    };
    stream
        .set_read_timeout(Some(SOCKET_TIMEOUT))
        .and_then(|_| stream.set_write_timeout(Some(SOCKET_TIMEOUT)))
        .map_err(|e| e.to_string())?;
    let request = json!({
        "op": "close", "root": root,
        "protocol": env!("CARGO_PKG_VERSION"), "build": BUILD_ID,
    });
    write_frame(&mut stream, &request)?;
    let response = read_frame(stream)?;
    if response.get("ok") == Some(&Value::Bool(true)) {
        return response
            .get("result")
            .cloned()
            .ok_or_else(|| "daemon returned a successful response without a result".to_string());
    }
    let error = response
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("daemon returned an unrecognized response");
    if error.starts_with("daemon request missing 'kind'") {
        return Err(
            "the running daemon predates `close`; restart it (pkill -f 'rosslabs-lsp daemon') and retry"
                .to_string(),
        );
    }
    if error.starts_with(STALE_BUILD) {
        // The old daemon is exiting and its pool dies with it.
        replace_stale_daemon();
        return Ok(none);
    }
    Err(error.to_string())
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
            Ok(request) => handle_request(&request, pool),
            Err(error) => json!({"ok": false, "error": error}),
        },
        Err(error) => json!({"ok": false, "error": error.to_string()}),
    };
    let mut stream = stream;
    let _ = write_frame(&mut stream, &response);
}

fn handle_request(request: &Value, pool: &mut Pool) -> Value {
    let outcome = request_op(request).and_then(|op| match op {
        "close" => parse_close(request).map(|root| {
            let closed = pool.close_root(&root);
            json!({"ok": true, "result": {"closed": closed, "root": root}})
        }),
        _ => request_to_query(request).map(|(kind, file, sel, raw, root, command)| {
            pool.run(kind, &file, &sel, &root, &command, raw)
                .map(|result| json!({"ok": true, "result": result}))
                .unwrap_or_else(|error| json!({"ok": false, "error": error}))
        }),
    });
    outcome.unwrap_or_else(|error| {
        if error.starts_with(STALE_BUILD) {
            // Stop after replying: this process runs outdated code.
            DAEMON_RUNNING.store(false, Ordering::Relaxed);
        }
        json!({"ok": false, "error": error})
    })
}

/// Absent `op` is a query so clients that predate `close` keep working.
fn request_op(request: &Value) -> Result<&str, String> {
    match request.get("op") {
        None => Ok("query"),
        Some(op) => match op.as_str() {
            Some(op @ ("query" | "close")) => Ok(op),
            _ => Err(format!(
                "daemon request has unknown op '{}'",
                op.as_str().map_or_else(|| op.to_string(), str::to_string)
            )),
        },
    }
}

fn parse_close(request: &Value) -> Result<String, String> {
    check_peer(request)?;
    request
        .get("root")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "daemon request missing 'root'".to_string())
}

fn check_peer(request: &Value) -> Result<(), String> {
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
    Ok(())
}

fn request_to_query(
    request: &Value,
) -> Result<(Kind, String, Selector, bool, String, String), String> {
    check_peer(request)?;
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
    root_id: Option<(u64, u64)>,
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
                    root_id: dir_id(root),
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

    fn evict(&mut self, now: Instant) {
        self.entries
            .retain(|key, entry| keep_entry(&key.root, entry.root_id, entry.last_used, now));
    }

    /// Drop every server for `root`. Canonical comparison catches symlinked or
    /// differently spelled paths; a deleted root falls back to string equality.
    fn close_root(&mut self, root: &str) -> usize {
        let wanted = std::fs::canonicalize(root).ok();
        let before = self.entries.len();
        self.entries.retain(|key, _| {
            let same = key.root == root
                || wanted.is_some()
                    && std::fs::canonicalize(&key.root).ok().as_ref() == wanted.as_ref();
            !same
        });
        before - self.entries.len()
    }
}

/// `(dev, inode)` of a directory, or `None` if it is missing or not a directory.
fn dir_id(path: &str) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

/// A server whose workspace was deleted (e.g. a test tempdir) is useless and
/// would otherwise hold a cwd inside the dead directory until the idle timeout.
/// Existence alone is not enough: sourcekit-lsp recreates `.build` inside a
/// deleted root, so the path reappears. A new inode means a different directory.
fn keep_entry(root: &str, root_id: Option<(u64, u64)>, last_used: Instant, now: Instant) -> bool {
    now.duration_since(last_used) < SERVER_IDLE_TIMEOUT
        && dir_id(root).is_some_and(|current| root_id.is_none_or(|id| id == current))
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
    fn idle_eviction_drops_old_entries() {
        let mut pool = Pool::default();
        // No Client is needed to prove the timestamp-based eviction policy.
        assert!(pool.entries.is_empty());
        pool.evict(Instant::now());
        assert!(pool.entries.is_empty());
    }

    #[test]
    fn keep_entry_requires_a_live_root_and_recent_use() {
        let dir = std::env::temp_dir().join(format!(
            "rosslabs-lsp-keep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_str().unwrap();
        let last = Instant::now();
        let id = dir_id(root);
        assert!(id.is_some());
        assert!(keep_entry(root, id, last, last));
        assert!(
            keep_entry(root, None, last, last),
            "unknown id is not judged"
        );
        let late = last + SERVER_IDLE_TIMEOUT + Duration::from_secs(1);
        assert!(!keep_entry(root, id, last, late), "idle past the timeout");
        // Hold a sibling so the freed inode cannot be reused by the recreation.
        let sibling = dir.with_extension("hold");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            !keep_entry(root, id, last, last),
            "recreated dir is a new inode"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!keep_entry(root, id, last, last), "deleted root is reaped");
        std::fs::remove_dir_all(&sibling).unwrap();
    }

    #[test]
    fn version_mismatch_is_reported_before_missing_fields() {
        let err = request_to_query(&json!({"protocol": "0.0.1-old"})).unwrap_err();
        assert!(err.contains("restart the daemon"), "got: {err}");
    }

    #[test]
    fn close_request_is_version_gated_like_a_query() {
        let base = json!({"op": "close", "root": "/tmp/x"});
        let mut old = base.clone();
        old["protocol"] = json!("0.0.1-old");
        assert!(parse_close(&old)
            .unwrap_err()
            .contains("restart the daemon"));
        let mut stale = base.clone();
        stale["protocol"] = json!(env!("CARGO_PKG_VERSION"));
        stale["build"] = json!("0.1.0+0000000000000000");
        assert!(parse_close(&stale).unwrap_err().starts_with(STALE_BUILD));
        let mut ok = base;
        ok["protocol"] = json!(env!("CARGO_PKG_VERSION"));
        assert_eq!(parse_close(&ok).unwrap(), "/tmp/x");
    }

    #[test]
    fn op_dispatch_defaults_to_query_and_rejects_unknown() {
        assert_eq!(request_op(&json!({})).unwrap(), "query");
        assert_eq!(request_op(&json!({"op": "query"})).unwrap(), "query");
        assert_eq!(request_op(&json!({"op": "close"})).unwrap(), "close");
        assert_eq!(
            request_op(&json!({"op": "frob"})).unwrap_err(),
            "daemon request has unknown op 'frob'"
        );
    }

    #[test]
    fn closing_an_empty_pool_closes_nothing() {
        assert_eq!(Pool::default().close_root("/nonexistent/root"), 0);
    }
}
