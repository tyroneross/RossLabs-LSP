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
        let root = workspace_root(std::path::Path::new(file));
        let tree = match outline(client, &uri, &root) {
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
            "unknown whether any file defines '{name}': the server could not outline {} of {} \
             candidate files ({}). Retry once it has loaded, or use rg -w '{base}'",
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
    let mut ready = true;
    let result = match kind {
        Kind::Symbols => match outline(client, &uri, root)? {
            Outline::Ready(tree) => tree,
            Outline::Unknown { why, workspace_error } => {
                return Ok(unknown_envelope(kind, abs, server, root, &why, workspace_error));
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
                Selector::Symbol { path } => match outline(client, &uri, root)? {
                    Outline::Ready(tree) => selector::resolve_symbol(&tree, path)?,
                    Outline::Unknown { why, workspace_error } => {
                        return Ok(unknown_envelope(kind, abs, server, root, &why, workspace_error));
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
            let answer;
            loop {
                let idle = client.wait_until_idle(Duration::from_secs(2));
                let attempt = client.request(method, params.clone());
                let a = match attempt {
                    Ok(a) => a,
                    Err(e) if is_retryable(&e) => {
                        if std::time::Instant::now() >= deadline {
                            return Err(format!("{e} (server never finished loading)"));
                        }
                        std::thread::sleep(Duration::from_millis(400));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let empty = matches!(&a, Value::Null) || a.as_array().is_some_and(|x| x.is_empty());
                // The TS/JS adapter awaits tsserver's completed semantic
                // request. No definitions/references is a valid result, not
                // a cold rust-analyzer indexing signal. Still honor explicit
                // loading progress and retryable cancellation responses.
                let completed_empty = idle
                    && matches!(
                        server.command,
                        "typescript-language-server" | "vscode-css-language-server"
                    );
                let broken = empty
                    && (client.workspace_error().is_some()
                        || (idle
                            && client.workspace_warning().is_some()
                            && cargo_load_failure(root).is_some()));
                if !empty || completed_empty || broken || std::time::Instant::now() >= deadline {
                    ready = !empty || completed_empty;
                    if ready {
                        client.mark_proven_ready();
                    }
                    answer = a;
                    break;
                }
                std::thread::sleep(Duration::from_millis(400));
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

    let empty = match &result {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        _ => false,
    };

    // Compact by default. A caller is an agent paying for every token of this
    // payload, and raw LSP locations carry a full URI plus a four-number range
    // per hit where `path:line` and the containing symbol are what get acted
    // on. Measured on this repo: raw output cost 3x what grep cost for the
    // same question; compacting is the difference between the tool saving
    // context and spending it. `--raw` keeps the untouched LSP shape.
    let result = if raw { result } else { compact(&result, root) };

    let mut envelope = json!({
        "query": format!("{kind:?}").to_lowercase(),
        "file": abs,
        "server": server.command,
        "root": root,
        "ready": ready,
        "result": result,
    });
    // An empty answer from a server that never finished indexing is unknown,
    // not negative. Say so rather than letting a caller treat it as fact.
    if empty && !ready {
        let load = client.workspace_error().map(str::to_string).or_else(|| {
            client
                .workspace_warning()
                .and_then(|_| cargo_load_failure(root))
        });
        envelope["warning"] = match load.as_deref() {
            Some(why) => {
                envelope["workspace_error"] = json!(why);
                json!(workspace_load_error(root, why))
            }
            None => json!(
                "server was still indexing when queried; an empty result here means \"unknown\", not \"none\""
            ),
        };
    }
    Ok(envelope)
}

/// Cargo's own error when it cannot load the workspace at `root` with its
/// dependencies (what rust-analyzer needs), or `None` when it loads or `root`
/// is not a Cargo workspace. Asked only when a server's answer is empty and its
/// status carries a warning, so a healthy project never pays for it.
fn cargo_load_failure(root: &str) -> Option<String> {
    if !std::path::Path::new(root).join("Cargo.toml").is_file() {
        return None;
    }
    let out = std::process::Command::new("cargo")
        .args(["metadata", "--offline", "--format-version", "1"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        return None;
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let first = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("cargo metadata failed with no message");
    Some(format!("cargo metadata: {first}"))
}

/// A file's symbol outline, or why it is not known yet.
pub(crate) enum Outline {
    Ready(Value),
    Unknown { why: String, workspace_error: Option<String> },
}

/// Ask for a file's outline, again while the server is still working on the
/// workspace.
///
/// An empty outline is ambiguous: a comment-only file has none, and a loading
/// server answers `[]` too, which used to surface as "no symbol named X" for a
/// symbol the file defines (et-project-page `HostAction`, 2026-11-24). An empty
/// answer counts only once the server is done: rust-analyzer's status says
/// quiescent, or a server without status reports no `$/progress` work. Busy
/// retries back off and stop at `INDEX_BUDGET` with `Unknown`, never absence.
pub(crate) fn outline(client: &mut Client, uri: &str, root: &str) -> Result<Outline, String> {
    let deadline = std::time::Instant::now() + INDEX_BUDGET;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let idle = client.wait_until_idle(left.min(Duration::from_secs(2)));
        let tree = match client.request(
            "textDocument/documentSymbol",
            json!({"textDocument": {"uri": uri}}),
        ) {
            Ok(t) => t,
            // ContentModified / ServerCancelled while loading: back off, ask again.
            Err(e) if is_retryable(&e) => {
                if std::time::Instant::now() >= deadline {
                    return Ok(Outline::Unknown {
                        why: format!("{e} (server never finished loading)"),
                        workspace_error: None,
                    });
                }
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }
            Err(e) => return Err(e),
        };
        if tree.as_array().is_some_and(|a| !a.is_empty()) {
            client.mark_proven_ready();
            return Ok(Outline::Ready(tree));
        }
        if let Some(why) = client.workspace_error() {
            return Ok(Outline::Unknown {
                why: workspace_load_error(root, why),
                workspace_error: Some(why.to_string()),
            });
        }
        // rust-analyzer reports a failed `cargo metadata` as a "warning", the same
        // health it uses for unrelated trouble. Only Cargo failing to load the
        // workspace itself counts as a load failure; any other warning falls
        // through to the normal readiness rules.
        if let (true, Some(_)) = (idle, client.workspace_warning()) {
            if let Some(why) = cargo_load_failure(root) {
                return Ok(Outline::Unknown {
                    why: workspace_load_error(root, &why),
                    workspace_error: Some(why),
                });
            }
        }
        let busy = client.reports_busy().unwrap_or(!idle);
        if !busy {
            return Ok(Outline::Ready(tree));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(Outline::Unknown {
                why: "the server was still indexing and returned no outline, so this is \
                      unknown, not absent"
                    .into(),
                workspace_error: None,
            });
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// The envelope for a query whose answer is not known yet: same shape as a
/// real answer, `ready: false`, the reason in `warning`, and the server's own
/// load error when it gave one.
fn unknown_envelope(
    kind: Kind,
    abs: &str,
    server: &registry::Server,
    root: &str,
    why: &str,
    workspace_error: Option<String>,
) -> Value {
    let mut envelope = json!({
        "query": format!("{kind:?}").to_lowercase(),
        "file": abs,
        "server": server.command,
        "root": root,
        "ready": false,
        "result": Value::Null,
        "warning": why,
    });
    if let Some(e) = workspace_error {
        envelope["workspace_error"] = json!(e);
    }
    envelope
}

/// The message for a workspace the server says it cannot load. Answers stay empty
/// until the project loads, so the caller needs the server's reason, not "indexing".
fn workspace_load_error(root: &str, why: &str) -> String {
    let first = why.lines().find(|l| !l.trim().is_empty()).unwrap_or(why).trim();
    format!(
        "the server could not load the workspace at {root}, so every answer is unknown until \
         it loads: {first}"
    )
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

    /// The Rune pilot without `vendor/rune`: Cargo cannot load the workspace, and
    /// that, not an arbitrary server warning, is what counts as a load failure.
    #[test]
    fn cargo_load_failure_names_a_workspace_cargo_cannot_load() {
        let tmp = std::env::temp_dir().join(format!("lsp-cargo-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("good/src")).unwrap();
        std::fs::create_dir_all(tmp.join("broken/src")).unwrap();
        let pkg = "[package]\nname = \"x\"\nversion = \"0.0.0\"\nedition = \"2021\"\n";
        std::fs::write(tmp.join("good/Cargo.toml"), pkg).unwrap();
        std::fs::write(tmp.join("good/src/lib.rs"), "").unwrap();
        std::fs::write(
            tmp.join("broken/Cargo.toml"),
            format!("{pkg}[dependencies]\nmissing = {{ path = \"vendor/missing\" }}\n"),
        )
        .unwrap();
        std::fs::write(tmp.join("broken/src/lib.rs"), "").unwrap();
        let at = |d: &str| cargo_load_failure(&tmp.join(d).to_string_lossy());
        assert_eq!(at("good"), None);
        assert!(at("broken").is_some_and(|e| e.starts_with("cargo metadata:")), "{:?}", at("broken"));
        assert_eq!(at("absent"), None, "a folder with no Cargo.toml is not a Cargo failure");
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
