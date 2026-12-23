// SPDX-License-Identifier: Apache-2.0
//! Record every safe locator before checking content. Use the same bytes for
//! validation and hashing, so a receipt cannot describe a later read.
use super::{digest, field, Check, Problem, DICTIONARY};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub(super) struct Snapshot {
    pub record: Value,
    pub day: i64,
    files: HashMap<String, Vec<u8>>,
}

impl Snapshot {
    pub fn new() -> Self {
        let day = crate::compat::today_days();
        Self {
            record: json!({"version":1,"discovery":"partial","entries":[],
            "brief_sha256":null,"mapping_sha256":null,"dictionary_sha256":digest(DICTIONARY),
            "validator_build":env!("ROSSLABS_LSP_BUILD_ID"),"day":day}),
            day,
            files: HashMap::new(),
        }
    }

    pub fn input(&mut self, path: &str, key: &str) -> Check<Value> {
        let bytes = fs::read(path).map_err(|e| Problem("input_unreadable", e.to_string()))?;
        self.record[key] = json!(digest(&bytes));
        serde_json::from_slice(&bytes).map_err(|e| Problem("invalid_json", e.to_string()))
    }

    pub fn paths(&self) -> Vec<&Value> {
        self.record["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| &v["path"])
            .collect()
    }

    pub fn collect(&mut self, root: &Path, locators: &[(&Value, &str)]) -> Check<()> {
        let mut error = None;
        let mut missing = None;
        for &(owner, key) in locators {
            let name = match field(owner, key) {
                Ok(n) => n,
                Err(e) => {
                    error.get_or_insert(e);
                    continue;
                }
            };
            let path = match checked_path(root, name) {
                Ok(p) => p,
                Err(e) => {
                    error = Some(e);
                    continue;
                }
            };
            let sha = match path {
                None => {
                    missing
                        .get_or_insert(Problem("source_missing", format!("missing source {name}")));
                    None
                }
                Some(p) => match fs::read(p) {
                    Ok(bytes) => {
                        let hash = digest(&bytes);
                        self.files.insert(name.to_owned(), bytes);
                        Some(hash)
                    }
                    Err(e) => {
                        error.get_or_insert(Problem("source_unreadable", format!("{name}: {e}")));
                        continue;
                    }
                },
            };
            self.record["entries"].as_array_mut().unwrap().push(json!({
                "path":name,"reason":key,"present":sha.is_some(),"sha256":sha
            }));
        }
        if let Some(e) = error {
            return Err(e);
        }
        self.record["discovery"] = json!("complete");
        missing.map_or(Ok(()), Err)
    }

    pub fn text(&self, name: &str) -> Check<&str> {
        let bytes = self.files.get(name).ok_or("unknown source")?;
        std::str::from_utf8(bytes).map_err(|e| Problem("source_invalid", format!("{name}: {e}")))
    }
    pub fn json(&self, name: &str) -> Check<Value> {
        serde_json::from_str(self.text(name)?)
            .map_err(|e| Problem("source_invalid", format!("{name}: {e}")))
    }
}

// The host and reviewer require direct paths. Reject symlinks at every
// component, even for an in-tree destination or a missing leaf.
fn checked_path(root: &Path, name: &str) -> Check<Option<PathBuf>> {
    let path = Path::new(name);
    let escape = || Problem("path_escape", format!("unsafe app path {name}"));
    if name.contains('\0')
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(escape());
    }
    let mut current = root.to_owned();
    for part in path.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => return Err(escape()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Problem("source_unreadable", format!("{name}: {e}"))),
        }
    }
    let file = current.canonicalize().map_err(|_| escape())?;
    if file != current {
        return Err(escape());
    }
    if !file.is_file() {
        return Err(Problem(
            "source_invalid",
            format!("expected a file: {name}"),
        ));
    }
    Ok(Some(file))
}
