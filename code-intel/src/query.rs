// SPDX-FileCopyrightText: 2026 Tyrone Ross, Jr <46267523+tyroneross@users.noreply.github.com>
// SPDX-License-Identifier: Apache-2.0

//! The shared core. Both adapters — CLI and MCP — call only this.
//!
//! Keeping every query here is what makes the two surfaces one tool rather
//! than two: adding a third adapter later costs a translation layer, not a
//! second implementation.

use crate::daemon;
use crate::lsp::{self, Client};
use crate::registry;
use crate::selector::{self, Selector};
use crate::ui;
use serde_json::{json, Value};
use std::time::Duration;

/// How long a server may index before a positional query gives up waiting.
/// rust-analyzer on a cold `target/` and jdtls on a large classpath are the
/// cases this exists for.
const INDEX_BUDGET: Duration = Duration::from_secs(60);

/// Queries the tool can answer. One variant per LSP request we expose.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Definition,
    References,
    Hover,
    Symbols,
    Diagnostics,
    Ui,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "def" | "definition" => Kind::Definition,
            "refs" | "references" => Kind::References,
            "hover" => Kind::Hover,
            "symbols" => Kind::Symbols,
            "diag" | "diagnostics" => Kind::Diagnostics,
            "ui" | "ui-contract" => Kind::Ui,
            _ => return None,
        })
    }
    /// Position-taking queries need line:col; whole-file ones do not.
    pub fn needs_position(self) -> bool {
        matches!(self, Kind::Definition | Kind::References | Kind::Hover)
    }
}

/// Find the workspace root by walking up for a project marker.
///
/// The server is spawned here, so getting it wrong means the server indexes
/// the wrong tree and answers about the wrong code.
pub fn workspace_root(path: &std::path::Path) -> String {
    const MARKERS: &[&str] = &[
        ".git",
        "Cargo.toml",
        "pyproject.toml",
        "package.json",
        "jsconfig.json",
        "tsconfig.json",
        "go.mod",
        "Package.swift",
        "compile_commands.json",
    ];
    let start = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    // A Rust file belongs to its Cargo workspace, whatever other markers sit
    // between the file and its crate (a `src/package.json` must not win).
    if path.extension().is_some_and(|e| e == "rs") {
        if let Some(root) = start.and_then(cargo_workspace_root) {
            return root.to_string_lossy().into_owned();
        }
    }
    let mut dir = start;
    while let Some(d) = dir {
        if MARKERS.iter().any(|m| d.join(m).exists()) {
            return d.to_string_lossy().into_owned();
        }
        dir = d.parent();
    }
    path.parent()
        .unwrap_or(std::path::Path::new("."))
        .to_string_lossy()
        .into_owned()
}

/// The Cargo workspace that owns the crate around `dir`, as Cargo itself
/// resolves it.
///
/// A crate inside a workspace has its own `Cargo.toml`, so the nearest marker is
/// the crate, and rust-analyzer started there indexes one crate without its
/// siblings: every cross-crate answer came back empty or "still indexing"
/// (Easy Terminal Rune pilot, 2026-11-24). Membership has rules a folder walk
/// cannot reproduce (`members` globs, `exclude`, `package.workspace`, nested
/// workspaces), so Cargo answers: `cargo locate-project --workspace` (~40 ms,
/// offline). If Cargo is missing or rejects the manifest, the crate's own folder
/// is the root: narrower answers, never another project's. `None` when no
/// `Cargo.toml` sits between `dir` and the repository's `.git`.
fn cargo_workspace_root(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut cur = Some(dir);
    let krate = loop {
        let d = cur?;
        if d.join("Cargo.toml").is_file() {
            break d;
        }
        if d.join(".git").exists() {
            return None;
        }
        cur = d.parent();
    };
    let out = std::process::Command::new("cargo")
        .args(["locate-project", "--workspace", "--message-format", "plain", "--offline"])
        .current_dir(krate)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let located = out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| std::path::PathBuf::from(s.trim()))
        .and_then(|manifest| manifest.parent().map(std::path::Path::to_path_buf));
    Some(located.unwrap_or_else(|| krate.to_path_buf()))
}

/// Run one query and return a JSON envelope.
///
/// The envelope is identical for both adapters — the CLI prints it, the MCP
/// adapter wraps it in a tool result. Neither reformats it.
pub fn run(kind: Kind, file: &str, sel: Selector, raw: bool) -> Result<Value, String> {
    let abs = std::fs::canonicalize(file)
        .map_err(|e| format!("cannot resolve {file}: {e}"))?
        .to_string_lossy()
        .into_owned();

    if kind == Kind::Ui {
        return Ok(json!({
            "file": abs,
            "query": "ui",
            "ready": true,
            "result": ui::inspect(&abs)?,
        }));
    }

    let server = registry::for_path(&abs)
        .ok_or_else(|| format!("no language server registered for {abs}"))?;
    if !registry::is_installed(server) {
        return Err(format!(
            "{} is not installed — install it with: {}",
            server.command, server.install
        ));
    }

    let root = workspace_root(std::path::Path::new(&abs));
    if daemon::is_poolable(server) {
        if let Some(result) = daemon::try_run(kind, &abs, &sel, &root, server.command, raw)? {
            return Ok(result);
        }
    }
    let mut client = Client::start(server, &root)?;
    run_with_client(kind, &abs, &sel, &root, server, &mut client, raw)
}

/// Directories never worth scanning for a symbol: VCS data, build output,
/// dependency trees. Hidden directories are skipped as well.
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "build",
    "dist",
    "out",
    "vendor",
    "__pycache__",
    "DerivedData",
];
const MAX_SCAN_FILES: usize = 20_000;
const MAX_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_CANDIDATES: usize = 40;

/// Resolve a symbol by name without a file, for shell-only hosts.
///
/// `path` may be a file (resolved exactly like MCP's `{file, symbol}`) or a
/// directory, default the current one. For a directory, files of a registered
/// language that contain the name as a whole word are candidates; each
/// candidate's own symbol tree decides whether it *defines* the name, using
/// the same `selector::resolve_symbol` the MCP path uses. Exactly one
/// defining file is required: several are refused with the list, never
/// guessed.
pub fn run_named(kind: Kind, name: &str, path: Option<&str>, raw: bool) -> Result<Value, String> {
    let symbol_path: Vec<String> = name
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let leaf = symbol_path
        .last()
        .cloned()
        .ok_or("--symbol needs a non-empty name")?;
    let base = leaf.split('(').next().unwrap_or(&leaf).trim().to_string();
    let target = path.unwrap_or(".");
    let meta = std::fs::metadata(target).map_err(|e| format!("cannot resolve {target}: {e}"))?;
    if meta.is_file() {
        return run(
            kind,
            target,
            Selector::Symbol {
                path: symbol_path.clone(),
            },
            raw,
        );
    }

    let root_dir = std::fs::canonicalize(target).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut scanned = 0usize;
    scan_candidates(&root_dir, &base, &mut files, &mut scanned);
    if files.is_empty() {
        return Err(format!(
            "no file of a supported language under {} mentions '{base}' (scanned {scanned} files); try rg -w '{base}'",
            root_dir.display()
        ));
    }
    files.truncate(MAX_CANDIDATES);

    // One client per server, reused across that server's candidate files.
    let mut clients: Vec<(&'static str, Client)> = Vec::new();
    let mut defining: Vec<(String, &'static registry::Server)> = Vec::new();
    let mut ambiguous: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut last_err = String::new();
    for file in &files {
        let Some(server) = registry::for_path(file) else {
            continue;
        };
        if !registry::is_installed(server) {
            last_err = format!("{} is not installed — {}", server.command, server.install);
            continue;
        }
        let idx = match clients.iter().position(|(c, _)| *c == server.command) {
            Some(i) => i,
            None => {
                let root = workspace_root(std::path::Path::new(file));
                match Client::start(server, &root) {
                    Ok(c) => {
                        clients.push((server.command, c));
                        clients.len() - 1
                    }
                    Err(e) => {
                        last_err = e;
                        continue;
                    }
                }
            }
        };
        let client = &mut clients[idx].1;
        let language = registry::document_language_id(file).unwrap_or(server.language_id);
        let Ok(uri) = client.open(file, language) else {
            continue;
        };
        let tree = match outline(client, &uri) {
            Ok(Outline::Ready(tree)) => tree,
            Ok(Outline::Unknown { why, .. }) => {
                unknown.push(format!("{file}: {why}"));
                continue;
            }
            Err(e) => {
                unknown.push(format!("{file}: {e}"));
                continue;
            }
        };
        match selector::resolve_symbol(&tree, &symbol_path) {
            Ok(_) => defining.push((file.clone(), server)),
            Err(e) if e.contains("ambiguous") => ambiguous.push(format!("{file}: {e}")),
            Err(_) => {}
        }
    }

    match (defining.len(), ambiguous.len()) {
        (1, 0) => {
            let (file, server) = defining.remove(0);
            if daemon::is_poolable(server) {
                // Hand off to the warm pool: the discovery client never
                // indexed the workspace, the pooled one may have.
                drop(clients);
                return run(kind, &file, Selector::Symbol { path: symbol_path }, raw);
            }
            let root = workspace_root(std::path::Path::new(&file));
            let idx = clients
                .iter()
                .position(|(c, _)| *c == server.command)
                .expect("client exists for the defining file");
            let sel = Selector::Symbol { path: symbol_path };
            run_with_client(kind, &file, &sel, &root, server, &mut clients[idx].1, raw)
        }
        (0, 0) if !unknown.is_empty() => Err(format!(
            "unknown whether any file defines '{name}': {} of {} candidate files could not be \
             outlined ({}). Use rg -w '{base}', or retry if the reason is the server loading",
            unknown.len(),
            files.len(),
            unknown.first().map(String::as_str).unwrap_or("")
        )),
        (0, 0) => Err(format!(
            "no file defines '{name}' among {} candidate files that mention it{}; pass --path <file> or use rg -w '{base}'",
            files.len(),
            if last_err.is_empty() {
                String::new()
            } else {
                format!(" (last error: {last_err})")
            }
        )),
        _ => {
            let mut list: Vec<String> = defining.into_iter().map(|(f, _)| f).collect();
            list.extend(ambiguous);
            Err(format!(
                "'{name}' is defined in more than one place: {}. Pass --path <file> or qualify it as Parent/{leaf}",
                list.join("; ")
            ))
        }
    }
}

fn scan_candidates(dir: &std::path::Path, word: &str, out: &mut Vec<String>, scanned: &mut usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if *scanned >= MAX_SCAN_FILES {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            scan_candidates(&path, word, out, scanned);
        } else if ft.is_file() {
            let p = path.to_string_lossy().into_owned();
            if registry::for_path(&p).is_none() {
                continue;
            }
            *scanned += 1;
            if entry.metadata().is_ok_and(|m| m.len() > MAX_SCAN_BYTES) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                if contains_word(&text, word) {
                    out.push(p);
                }
            }
        }
    }
}

/// True when `word` occurs in `text` bounded by non-identifier characters.
fn contains_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut start = 0;
    while let Some(i) = text[start..].find(word) {
        let at = start + i;
        let end = at + word.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            return true;
        }
        start = end;
    }
    false
}

/// Run against an initialized client. The direct CLI/MCP path and daemon path
/// intentionally share this function so pooling cannot change output shape.
pub(crate) fn run_with_client(
    kind: Kind,
    abs: &str,
    sel: &Selector,
    root: &str,
    server: &registry::Server,
    client: &mut Client,
    raw: bool,
) -> Result<Value, String> {
    let language = registry::document_language_id(abs).unwrap_or(server.language_id);
    let uri = client.open(abs, language)?;

    // Whether the server produced a usable answer rather than an early empty.
    let ready = true;
    let result = match kind {
        Kind::Symbols => match outline(client, &uri)? {
            Outline::Ready(tree) => tree,
            Outline::Unknown { why, health, reply } => {
                let result = if raw { reply } else { Value::Null };
                return Ok(unknown_envelope(kind, abs, server, root, &why, health, result));
            }
        },
        Kind::Diagnostics => client.wait_diagnostics(&uri, Duration::from_secs(30))?,
        _ => {
            // Resolve the selector to a concrete position. A symbol path is
            // looked up in this file's own symbol tree, so it stays correct
            // when unrelated lines above it move.
            let position = match sel {
                Selector::Position { line, col } => {
                    let text = std::fs::read_to_string(abs).map_err(|e| e.to_string())?;
                    lsp::to_lsp_position(&text, *line, *col)?
                }
                Selector::Symbol { path } => match outline(client, &uri)? {
                    Outline::Ready(tree) => selector::resolve_symbol(&tree, path)?,
                    Outline::Unknown { why, health, .. } => {
                        return Ok(unknown_envelope(kind, abs, server, root, &why, health, Value::Null));
                    }
                },
                Selector::Whole => return Err("this query needs a symbol or position".into()),
            };
            let (method, extra) = match kind {
                Kind::Definition => ("textDocument/definition", json!({})),
                Kind::References => (
                    "textDocument/references",
                    json!({"context": {"includeDeclaration": false}}),
                ),
                Kind::Hover => ("textDocument/hover", json!({})),
                _ => unreachable!("position kinds are exhaustive here"),
            };
            let mut params = json!({
                "textDocument": {"uri": uri},
                "position": position,
            });
            if let (Some(p), Some(e)) = (params.as_object_mut(), extra.as_object()) {
                for (k, v) in e {
                    p.insert(k.clone(), v.clone());
                }
            }
            // Retry until the server produces an answer or the budget runs out.
            //
            // Progress notifications alone are not a sufficient readiness
            // signal: rust-analyzer answers `[]` in milliseconds before it has
            // begun reporting progress at all, so a one-shot query silently
            // returns a false negative. Asking again until it answers is the
            // readiness policy for those indexers; completed TS/JS requests are
            // handled separately below.
            let deadline = std::time::Instant::now() + INDEX_BUDGET;
            // tsserver and the CSS service answer only once their request has
            // completed, so an empty reply from an idle one is real. Other
            // servers without status keep the old rule: empty is never trusted.
            let trust_idle = matches!(
                server.command,
                "typescript-language-server" | "vscode-css-language-server"
            );
            let answer;
            let mut confirmed = false;
            loop {
                let idle = client.wait_until_idle(Duration::from_secs(2));
                let a = match client.request(method, params.clone()) {
                    Ok(a) => a,
                    // An error, as on main, so the daemon drops a server that
                    // keeps cancelling instead of handing it to the next caller.
                    Err(e) if is_retryable(&e) => {
                        if std::time::Instant::now() >= deadline {
                            return Err(format!("{e} (no usable answer before the deadline)"));
                        }
                        std::thread::sleep(Duration::from_millis(400));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let empty = matches!(&a, Value::Null) || a.as_array().is_some_and(|x| x.is_empty());
                if !empty {
                    client.mark_proven_ready();
                    answer = a;
                    break;
                }
                match classify_empty(client, idle, trust_idle, true, deadline, &mut confirmed) {
                    Empty::Real => {
                        client.mark_proven_ready();
                        answer = a;
                        break;
                    }
                    Empty::Unknown { why, health } => {
                        let raw_empty = if raw { a } else { Value::Null };
                        return Ok(unknown_envelope(kind, abs, server, root, &why, health, raw_empty));
                    }
                    Empty::Retry => std::thread::sleep(Duration::from_millis(400)),
                }
            }
            answer
        }
    };

    // Name the symbol containing each hit. "registry.rs:107" tells a caller
    // where; "tests/maps_extension_to_server" tells them what — which is the
    // difference between a line number and a fact they can act on.
    let result = if matches!(kind, Kind::References | Kind::Definition) {
        annotate_containers(client, server, &result)
    } else {
        result
    };



    // Compact by default. A caller is an agent paying for every token of this
    // payload, and raw LSP locations carry a full URI plus a four-number range
    // per hit where `path:line` and the containing symbol are what get acted
    // on. Measured on this repo: raw output cost 3x what grep cost for the
    // same question; compacting is the difference between the tool saving
    // context and spending it. `--raw` keeps the untouched LSP shape.
    let result = if raw { result } else { compact(&result, root) };

    let envelope = json!({
        "query": format!("{kind:?}").to_lowercase(),
        "file": abs,
        "server": server.command,
        "root": root,
        "ready": ready,
        "result": result,
    });
    // Every unknown answer returned early through `unknown_envelope`; what
    // reaches here is an answer the server finished.
    Ok(envelope)
}

/// A file's symbol outline, or why it is not known yet.
pub(crate) enum Outline {
    Ready(Value),
    Unknown { why: String, health: Option<Value>, reply: Value },
}

fn health_json_of(health: &str, message: &str) -> Option<Value> {
    Some(json!({"health": health, "message": message}))
}

/// What an empty reply means, judged from what the server said during and
/// before the request.
enum Empty {
    /// The server finished and is healthy: nothing is the answer.
    Real,
    /// It finished in a degraded state, or the budget ran out while it worked.
    Unknown { why: String, health: Option<Value> },
    /// It is still working: ask again.
    Retry,
}

/// Judge an empty reply. Status absorbed while the request ran counts: busy
/// means retry; finished and healthy means real; finished under a "warning" or
/// "error" status means unknown with the server's own message, because that
/// health also covers trouble unrelated to this answer and so proves neither
/// absence nor a load failure. A server that never reports status is judged by
/// `$/progress` idleness when `trust_idle`, otherwise it counts as busy until
/// the deadline, as before status support existed.
fn classify_empty(
    client: &Client,
    idle: bool,
    trust_idle: bool,
    position: bool,
    deadline: std::time::Instant,
    confirmed: &mut bool,
) -> Empty {
    let health = client
        .health_note()
        .map(|(h, m)| (h, m.lines().find(|l| !l.trim().is_empty()).unwrap_or(m).trim().to_string()));
    // Progress outstanding after the reply outranks a cached status: a pooled
    // client can still hold "quiescent" from the previous query.
    let health_json = health.as_ref().and_then(|(h, m)| health_json_of(h, m));
    // Position queries (refs, def, hover) keep main's rule: only a server whose
    // completed request is authoritative (`trust_idle`) can make "nothing" the
    // answer. A workspace-wide status cannot prove one query finished: a cached
    // or late status races the reply (Codex review rounds 5 and 6). Status still
    // ends the wait early when the server reports degraded health.
    let busy = client.progress_outstanding()
        || if position {
            !(idle && trust_idle)
        } else {
            client.reports_busy().unwrap_or(!(idle && trust_idle))
        };
    if position && busy {
        if let (Some(false), Some((h, m))) = (client.reports_busy(), health.as_ref()) {
            return Empty::Unknown {
                why: format!(
                    "the server returned nothing while reporting {h} health, so this is \
                     unknown, not absent. It says: {m}"
                ),
                health: health_json,
            };
        }
    }
    if !busy {
        // A status-backed healthy empty is asked again once: a status from before
        // this request (or one not yet sent) cannot alone make "nothing" the
        // answer. Servers without status keep their one-shot behaviour.
        let status_backed = client.reports_busy().is_some();
        if status_backed && health.is_none() && !*confirmed && std::time::Instant::now() < deadline {
            *confirmed = true;
            return Empty::Retry;
        }
        return match health {
            None => Empty::Real,
            Some((h, m)) => Empty::Unknown {
                why: format!(
                    "the server returned nothing while reporting {h} health, so this is \
                     unknown, not absent. It says: {m}"
                ),
                health: health_json,
            },
        };
    }
    *confirmed = false;
    if std::time::Instant::now() < deadline {
        return Empty::Retry;
    }
    Empty::Unknown {
        why: match &health {
            None => "no usable answer arrived before the deadline, so this is unknown, not \
                     absent"
                .into(),
            Some((h, m)) => format!(
                "no usable answer arrived before the deadline, so this is unknown, not \
                 absent. The server's last {h} status says: {m}"
            ),
        },
        health: health_json,
    }
}

/// Ask for a file's outline, again while the server is still working on the
/// workspace.
///
/// An empty outline is ambiguous: a comment-only file has none, and a loading
/// server answers `[]` or null too, which used to surface as "no symbol named X"
/// for a symbol the file defines (et-project-page `HostAction`, 2026-11-24).
/// `classify_empty` decides; outlines trust `$/progress` idleness for servers
/// without status, since an outline needs no workspace index.
pub(crate) fn outline(client: &mut Client, uri: &str) -> Result<Outline, String> {
    let deadline = std::time::Instant::now() + INDEX_BUDGET;
    let mut confirmed = false;
    let mut first = true;
    // Once the server has cancelled this outline, only a non-empty outline
    // settles it: empties after a cancellation stay unknown (Codex round 7).
    let mut cancelled = false;
    loop {
        // The first request goes out at once, as on main: a server without
        // progress reporting must not pay the idle grace for a plain outline.
        let idle = if std::mem::take(&mut first) {
            !client.progress_outstanding()
        } else {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            client.wait_until_idle(left.min(Duration::from_secs(2)))
        };
        let tree = match client.request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri}}),
        ) {
            Ok(t) => t,
            // ContentModified / ServerCancelled while loading: back off, ask again.
            Err(e) if is_retryable(&e) => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!("{e} (no usable answer before the deadline)"));
                }
                cancelled = true;
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }
            Err(e) => return Err(e),
        };
        // No `mark_proven_ready` here: an outline is syntax-only, so it says
        // nothing about whether semantic requests (refs, def) are ready yet,
        // and marking it would skip their idle grace (Codex review round 8).
        if tree.as_array().is_some_and(|a| !a.is_empty()) {
            return Ok(Outline::Ready(tree));
        }
        if cancelled {
            if std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }
            return Ok(Outline::Unknown {
                why: "the server cancelled this outline and then returned nothing before the \
                      deadline, so this is unknown, not absent"
                    .into(),
                health: None,
                reply: tree,
            });
        }
        match classify_empty(client, idle, true, false, deadline, &mut confirmed) {
            Empty::Real => return Ok(Outline::Ready(tree)),
            Empty::Unknown { why, health } => {
                return Ok(Outline::Unknown { why, health, reply: tree })
            }
            Empty::Retry => std::thread::sleep(Duration::from_millis(400)),
        }
    }
}

/// The envelope for a query whose answer is not known yet: same shape as a
/// real answer, `ready: false`, `result: null`, the reason in `warning`, and
/// the server's last non-ok status in `server_health` when it gave one.
fn unknown_envelope(
    kind: Kind,
    abs: &str,
    server: &registry::Server,
    root: &str,
    why: &str,
    health: Option<Value>,
    result: Value,
) -> Value {
    let mut envelope = json!({
        "query": format!("{kind:?}").to_lowercase(),
        "file": abs,
        "server": server.command,
        "root": root,
        "ready": false,
        "result": result,
        "warning": why,
    });
    if let Some(h) = health {
        envelope["server_health"] = h;
    }
    envelope
}

/// Reduce LSP locations to what a caller acts on: a repo-relative path, a
/// 1-based line, and the symbol containing the hit.
///
/// Anything not recognised as a location list passes through untouched, so
/// hover and diagnostics keep their own shapes.
fn compact(result: &Value, root: &str) -> Value {
    let Some(items) = result.as_array() else {
        return result.clone();
    };
    let prefix = format!("file://{root}/");
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(|v| v.as_str());
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"));
        let (Some(uri), Some(range)) = (uri, range) else {
            out.push(item.clone());
            continue;
        };
        let line = range
            .get("start")
            .and_then(|s| s.get("line"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + 1;
        let path = percent_decode(uri.strip_prefix(&prefix).unwrap_or(uri));
        let mut o = serde_json::Map::new();
        o.insert("at".into(), json!(format!("{path}:{line}")));
        if let Some(sym) = item.get("in_symbol") {
            o.insert("in".into(), sym.clone());
        }
        out.push(Value::Object(o));
    }
    Value::Array(out)
}

/// Add `in_symbol` to each location by asking each referenced file for its
/// symbol tree and finding the innermost span containing the hit.
///
/// Best-effort: a file we cannot open simply keeps its bare location rather
/// than failing the whole query.
fn annotate_containers(client: &mut Client, server: &registry::Server, result: &Value) -> Value {
    let Some(items) = result.as_array() else {
        return result.clone();
    };
    let mut trees: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let mut item = item.clone();
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let line = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);

        if let (Some(uri), Some(line)) = (uri, line) {
            if !trees.contains_key(&uri) {
                let path = uri.strip_prefix("file://").unwrap_or(&uri);
                let decoded = percent_decode(path);
                let language =
                    registry::document_language_id(&decoded).unwrap_or(server.language_id);
                let opened = client.open(&decoded, language).is_ok();
                let tree = if opened {
                    client
                        .request(
                            "textDocument/documentSymbol",
                            json!({"textDocument": {"uri": uri}}),
                        )
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                trees.insert(uri.clone(), tree);
            }
            if let Some(tree) = trees.get(&uri) {
                if let Some(name) = selector::containing_symbol(tree, line) {
                    if let Some(o) = item.as_object_mut() {
                        o.insert("in_symbol".into(), json!(name));
                    }
                }
            }
        }
        out.push(item);
    }
    Value::Array(out)
}

/// Reverse `path_to_uri`'s percent-encoding.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// LSP's own "not ready, ask again" codes: ContentModified (-32801) and
/// ServerCancelled (-32802). rust-analyzer returns the former for the entire
/// window in which it is loading a workspace.
fn is_retryable(err: &str) -> bool {
    err.starts_with("[-32801]") || err.starts_with("[-32802]")
}

/// Report which registered servers are installed. Used by `doctor` and by the
/// MCP adapter so a host can see coverage without running a query.
pub fn doctor() -> Value {
    let servers: Vec<Value> = registry::SERVERS
        .iter()
        .map(|s| {
            let path = registry::which(s.command);
            let installed = path.is_some();
            let fallback = (s.language_id == "typescript")
                .then(registry::typescript_fallback_path)
                .flatten();
            let ready = installed && (s.language_id != "typescript" || fallback.is_some());
            json!({
                "language": s.language_id,
                "command": s.command,
                "extensions": s.extensions,
                "installed": installed,
                "ready": ready,
                "path": path.map(|p| p.to_string_lossy().into_owned()),
                "install": s.install,
                "runtime": if s.language_id == "typescript" {
                    json!({
                        "fallback_path": fallback.as_ref().map(|p| p.to_string_lossy().into_owned()),
                        "fallback_ready": fallback.is_some(),
                        "hint": registry::typescript_setup_hint(),
                    })
                } else { Value::Null },
            })
        })
        .collect();
    let installed = servers.iter().filter(|s| s["installed"] == true).count();
    let ready = servers.iter().filter(|s| s["ready"] == true).count();
    json!({
        "build": build_info(),
        "installed": installed,
        "ready": ready,
        "total": servers.len(),
        "servers": servers,
    })
}

/// Which source this binary was built from, so a stale install is visible.
pub fn build_info() -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("ROSSLABS_LSP_BUILD_COMMIT"),
        "date": env!("ROSSLABS_LSP_BUILD_DATE"),
        "id": env!("ROSSLABS_LSP_BUILD_ID"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_short_and_long_query_names() {
        assert_eq!(Kind::parse("def"), Some(Kind::Definition));
        assert_eq!(Kind::parse("references"), Some(Kind::References));
        assert_eq!(Kind::parse("nope"), None);
    }

    #[test]
    fn only_point_queries_need_a_position() {
        assert!(Kind::Definition.needs_position());
        assert!(!Kind::Symbols.needs_position());
        assert!(!Kind::Diagnostics.needs_position());
    }

    #[test]
    fn workspace_root_finds_the_marker_dir() {
        let here = std::env::current_dir().unwrap();
        let root = workspace_root(&here.join("src").join("query.rs"));
        assert!(std::path::Path::new(&root).join("Cargo.toml").exists());
    }

    /// The Easy Terminal layout that sent Rune queries to one crate (2026-11-24), plus
    /// the manifests a folder walk misreads (Codex review, 2026-11-25). Cargo decides.
    #[test]
    fn cargo_crates_resolve_to_the_workspace_cargo_uses() {
        let tmp = std::env::temp_dir().join(format!("lsp-cargo-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        let root = std::fs::canonicalize(&tmp).unwrap();
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        let krate = |rel: &str, extra: &str| {
            let name = rel.rsplit('/').next().unwrap();
            write(
                &format!("{rel}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\n{extra}"),
            );
            write(&format!("{rel}/src/lib.rs"), "");
        };
        write(
            "Cargo.toml",
            "[ workspace ]\nresolver = \"2\"\nmembers = [\"crates/*\"]\nexclude = [\n  \"./crates/model\", # standalone\n  \"vendor/\",\n]\n",
        );
        krate("crates/core", "");
        krate("crates/model", "");
        krate("vendor/dep", "");
        write("crates/core/src/package.json", "{}");
        write(
            "apps/pilot/Cargo.toml",
            "[workspace]\nmembers = [\"crates/page\"]\n",
        );
        krate("apps/pilot/crates/page", "");
        write("shared/Cargo.toml", "[workspace]\nmembers = [\"../apps/linked\"]\n");
        krate("apps/linked", "workspace = \"../../shared\"\n");
        let at = |rel: &str| workspace_root(&root.join(rel).join("src/lib.rs"));
        let s = |rel: &str| {
            let p = if rel.is_empty() { root.clone() } else { root.join(rel) };
            p.to_string_lossy().into_owned()
        };

        assert_eq!(at("crates/core"), s(""), "a glob member resolves to the outer workspace, past src/package.json");
        assert_eq!(at("crates/model"), s("crates/model"), "a ./-written exclude stays its own root");
        assert_eq!(at("vendor/dep"), s("vendor/dep"), "a trailing-slash exclude stays its own root");
        assert_eq!(at("apps/pilot/crates/page"), s("apps/pilot"), "the nearest [workspace] wins");
        assert_eq!(at("apps/linked"), s("shared"), "package.workspace points past ancestry");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    /// A crate inside a workspace folder that the workspace does not list: Cargo
    /// rejects it, and the crate's own folder is the safe root.
    #[test]
    fn a_crate_cargo_rejects_falls_back_to_its_own_folder() {
        let tmp = std::env::temp_dir().join(format!("lsp-cargo-stray-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        std::fs::create_dir_all(tmp.join("tools/stray/src")).unwrap();
        let root = std::fs::canonicalize(&tmp).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        std::fs::write(
            root.join("tools/stray/Cargo.toml"),
            "[package]\nname = \"stray\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        assert_eq!(
            workspace_root(&root.join("tools/stray/src/lib.rs")),
            root.join("tools/stray").to_string_lossy()
        );
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn a_crate_with_no_workspace_above_it_is_its_own_root() {
        let root = std::env::temp_dir().join(format!("lsp-cargo-solo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("tool/src")).unwrap();
        std::fs::write(root.join("tool/Cargo.toml"), "[package]\nname = \"tool\"\n").unwrap();
        assert_eq!(
            workspace_root(&root.join("tool/src/main.rs")),
            root.join("tool").to_string_lossy()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nested_javascript_config_is_the_project_root() {
        let root = std::env::temp_dir().join(format!("lsp-js-root-{}", std::process::id()));
        let plugin = root.join("plugins/planner");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        for marker in ["jsconfig.json", "tsconfig.json"] {
            std::fs::write(plugin.join(marker), "{}").unwrap();
            assert_eq!(
                workspace_root(&plugin.join("main.js")),
                plugin.to_string_lossy()
            );
            std::fs::remove_file(plugin.join(marker)).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn doctor_reports_every_registered_server() {
        let d = doctor();
        assert_eq!(d["total"], registry::SERVERS.len());
        assert!(d["servers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["command"].is_string()));
        assert!(d["servers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["ready"].is_boolean()));
    }

    #[test]
    fn doctor_reports_its_build() {
        let b = &doctor()["build"];
        for key in ["version", "commit", "date", "id"] {
            assert!(
                b[key].as_str().is_some_and(|s| !s.is_empty()),
                "build.{key} missing"
            );
        }
    }

    #[test]
    fn contains_word_respects_identifier_boundaries() {
        assert!(contains_word("fn run_named(x)", "run_named"));
        assert!(!contains_word("fn run_named_x()", "run_named"));
        assert!(!contains_word("xrun_named", "run_named"));
        assert!(contains_word("run_named", "run_named"));
    }

    #[test]
    fn named_lookup_without_any_mention_is_refused_before_spawning() {
        // Built at runtime so this source file does not itself mention it.
        let name = format!("{}{}", "zz_no_such", "_symbol_qq");
        let err = run_named(Kind::References, &name, Some("src"), false).unwrap_err();
        assert!(err.contains("mentions"), "got: {err}");
    }

    #[test]
    fn unknown_extension_is_rejected_before_spawning() {
        let err = run(Kind::Symbols, "Cargo.toml", Selector::Whole, false).unwrap_err();
        assert!(err.contains("no language server"), "got: {err}");
    }
}
