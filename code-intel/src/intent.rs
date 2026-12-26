// SPDX-License-Identifier: Apache-2.0
//! The app supplies the locators and the host supplies runtime observations.
mod panel;
mod snapshot;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use snapshot::Snapshot;
use std::{fs, path::Path};

const DICTIONARY: &str = include_str!("../../vocabulary/design-tokens/dictionary.json");
const LEGACY: &str = include_str!("../../vocabulary/design-tokens/history/v0.json");

fn vocabulary(map: &Value, snapshot: &mut Snapshot) -> Check<()> {
    let Some(pin) = map.get("vocabulary") else {
        return Ok(());
    };
    let bundle = match pin["version"].as_u64() {
        Some(0) => LEGACY,
        Some(1) => DICTIONARY,
        _ => {
            return Err(Problem(
                "unsupported_vocabulary",
                "select a supported vocabulary version".into(),
            ))
        }
    };
    let hash = digest(bundle);
    if pin["sha256"] != hash {
        return Err(Problem(
            "vocabulary_mismatch",
            "verify the vocabulary digest before updating the mapping".into(),
        ));
    }
    snapshot.record["dictionary_sha256"] = json!(hash);
    Ok(())
}

fn check_role(map: &Value, role: &str) -> Check<()> {
    let known = if map["vocabulary"]["version"] == 0 {
        serde_json::from_str::<Value>(LEGACY)
            .unwrap()
            .get(role)
            .is_some()
    } else {
        let registry = serde_json::from_str::<Value>(DICTIONARY).unwrap();
        registry["terms"][role]["type"] == "color" && registry["terms"][role]["status"] == "active"
    };
    if !known {
        return Err(Problem(
            "unknown_role",
            format!("unknown color role {role}"),
        ));
    }
    Ok(())
}

struct Problem(&'static str, String);
impl From<&str> for Problem {
    fn from(s: &str) -> Self {
        Self("invalid_input", s.into())
    }
}
type Check<T> = Result<T, Problem>;
fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn cli(args: &[String]) -> ! {
    let mut snapshot = Snapshot::new();
    let mut result = validate(args, &mut snapshot).unwrap_or_else(
        |Problem(issue, reason)| json!({"status":"unverified","reason":reason,"issue":issue}),
    );
    result["dependencies"] = json!(snapshot.paths());
    result["dependency_record"] = snapshot.record;
    println!("{}", serde_json::to_string_pretty(&result).unwrap());
    std::process::exit(match result["status"].as_str() {
        Some("match" | "exception") => 0,
        Some("drift") => 1,
        _ => 2,
    });
}

fn field<'a>(v: &'a Value, k: &str) -> Check<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| Problem("invalid_input", format!("missing {k}")))
}
fn read_json(path: &str) -> Check<Value> {
    let bytes = fs::read(path).map_err(|e| Problem("invalid_measurement", e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| Problem("invalid_measurement", e.to_string()))
}

fn color(value: &str) -> Check<()> {
    if value.len() != 7
        || !value.starts_with('#')
        || !value[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Problem("invalid_color", "expected opaque sRGB hex".into()));
    }
    Ok(())
}

// Support only a unique keyed builder chain and a single literal placeholder call.
// Never infer a role from the adjacent typed-text color.
fn placeholder(src: &str, key: &str) -> Check<(usize, String)> {
    let anchor = format!(".key(\"{key}\")");
    let mut found = src.match_indices(&anchor);
    let (start, _) = found.next().ok_or("missing field key")?;
    if found.next().is_some() || !src[..start].rsplit('\n').next().unwrap().trim().is_empty() {
        return Err("ambiguous field key".into());
    }
    let rest = &src[start..];
    let chain = rest.split_once(';').ok_or("unsupported builder")?.0;
    if chain.matches(".key(").count() != 1 || chain.matches(".placeholder(").count() != 1 {
        return Err("missing or ambiguous placeholder".into());
    }
    let (offset, line) = chain
        .lines()
        .enumerate()
        .find(|(_, l)| l.trim().starts_with(".placeholder(\""))
        .ok_or("unsupported placeholder")?;
    let variant = line
        .trim()
        .split_once("\", kit.colour(Colour::")
        .and_then(|(_, s)| s.strip_suffix("))"))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or("unsupported color expression")?;
    Ok((
        src[..start].bytes().filter(|b| *b == b'\n').count() + 1 + offset,
        variant.into(),
    ))
}

fn exception_valid(x: &Value, check: &Value, expected: &str, actual: &str, today: i64) -> bool {
    let expires = x["expires"].as_str().unwrap_or("");
    let Some(day) = crate::compat::civil_days(expires) else {
        return false;
    };
    day >= today
        && crate::compat::civil_date(day) == expires
        && ["subject", "kind", "role", "theme"]
            .iter()
            .all(|k| x[*k] == check[*k])
        && x["expected"] == expected
        && x["actual"] == actual
        && field(x, "reason").is_ok()
        && field(x, "decision").is_ok()
}

fn validate(args: &[String], snapshot: &mut Snapshot) -> Check<Value> {
    if !(3..=4).contains(&args.len()) {
        return Err("intent ROOT MAPPING BRIEF [MEASUREMENT]".into());
    }
    let map = snapshot.input(&args[1], "mapping_sha256");
    let brief = snapshot.input(&args[2], "brief_sha256");
    let (map, brief) = (map?, brief?);
    vocabulary(&map, snapshot)?;
    let root = Path::new(&args[0])
        .canonicalize()
        .map_err(|e| Problem("invalid_root", e.to_string()))?;
    if !root.is_dir() {
        return Err("expected a project directory".into());
    }
    if brief["schema"] != "rosslabs-designer.design-brief" || brief["version"] != 1 {
        return Err("expected Designer brief v1".into());
    }
    if brief
        .get("intent_unresolved")
        .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
    {
        return Err(Problem(
            "unresolved_intent",
            "resolve outstanding request clauses before acceptance".into(),
        ));
    }
    let checks = brief["intent_checks"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("no intent checks")?;
    let measurement = args.get(3).map(String::as_str);
    match map.get("format").and_then(Value::as_str) {
        Some("search-panel.v1" | "native-panel.v1") => {
            let mut out = panel::validate(snapshot, &root, &map, checks, measurement)?;
            if measurement.is_none() {
                // External proof mappings can still be measured, but only an app-owned
                // mapping can participate in a pinned, checkout-relative contract.
                if let (Ok(path), Ok(goal)) =
                    (Path::new(&args[1]).canonicalize(), field(&brief, "goal"))
                {
                    if let Ok(name) = path.strip_prefix(&root) {
                        let target = map.get("target").and_then(Value::as_str).unwrap_or(
                            if map["format"] == "native-panel.v1" {
                                "native"
                            } else {
                                "web"
                            },
                        );
                        if (map["format"] == "native-panel.v1" && target == "web")
                            || (map["format"] == "search-panel.v1"
                                && matches!(target, "native" | "macos" | "mobile"))
                        {
                            return Err("target conflicts with panel format".into());
                        }
                        let mut inputs = vec![json!(name)];
                        for path in snapshot.paths() {
                            if !inputs.contains(path) {
                                inputs.push(path.clone())
                            }
                        }
                        let mut rows = out["checks"].clone();
                        for row in rows.as_array_mut().ok_or("missing checks")? {
                            let obj = row.as_object_mut().ok_or("invalid check")?;
                            for key in ["actual", "status", "issue", "reason"] {
                                obj.remove(key);
                            }
                        }
                        out["contract"] = json!({"schema":"rosslabs.ui-contract.v1","target":target,
                            "goal":goal,"checks":rows,"inputs":inputs,"mapping":name,
                            "brief_sha256":snapshot.record["brief_sha256"],
                            "mapping_sha256":snapshot.record["mapping_sha256"],
                            "dictionary_sha256":snapshot.record["dictionary_sha256"]});
                    }
                }
            }
            return Ok(out);
        }
        Some(_) => return Err("unsupported mapping format".into()),
        None => {}
    }
    if checks.len() != 1 {
        return Err("expected one explicit intent".into());
    }
    let c = &checks[0];
    if c["kind"] != "placeholder.color" {
        return Err("unsupported check".into());
    }
    let role = field(c, "role")?;
    let theme = field(c, "theme")?;
    let subject = field(c, "subject")?;
    let target = &map["subjects"][subject];
    let discovered = snapshot.collect(
        &root,
        &[
            (&map, "tokens"),
            (&map, "declarations"),
            (target, "rust"),
            (target, "html"),
        ],
    );
    if target.is_null() {
        return Err(Problem("unmapped", "unmapped subject".into()));
    }
    discovered?;
    check_role(&map, role)?;
    let binding = map["roles"]
        .get(role)
        .ok_or_else(|| Problem("unmapped", "unmapped role".into()))?;
    if target["theme"] != theme {
        return Err("mockup theme differs from intent".into());
    }
    let key = field(binding, "key")?;
    let variant = field(binding, "variant")?;
    let tokens = field(&map, "tokens")?;
    let rust = field(target, "rust")?;
    let declarations = field(&map, "declarations")?;
    let html = field(target, "html")?;
    let selector = field(target, "selector")?;
    let data = snapshot.json(tokens)?;
    let expected = field(&data["themes"][theme], key)?;
    let declaration = format!("Self::{variant} => \"{key}\",");
    if snapshot
        .text(declarations)?
        .lines()
        .filter(|l| l.trim() == declaration)
        .count()
        != 1
    {
        return Err("unverified Rust variant to theme key".into());
    }
    let (line, observed) = placeholder(snapshot.text(rust)?, field(target, "key")?)?;
    let hash = digest(snapshot.text(html)?);
    let probe =
        json!({"file":html,"selector":selector,"sha256":hash,"property":"color","theme":theme});
    let mut out = json!({"status":"unverified","subject":subject,"role":role,"theme":theme,
        "expected":expected,"rust":{"file":rust,"line":line,"expected":variant,"actual":observed},
        "probe":probe,"native_runtime":"unverified"});
    if observed != variant {
        out["status"] = json!("drift");
        out["reason"] = json!("wrong Rust placeholder role");
        out["issue"] = json!("role_drift");
        return Ok(out);
    }
    let Some(path) = measurement else {
        out["issue"] = json!("measurement_required");
        out["reason"] = json!("measurement required");
        return Ok(out);
    };
    let measurement = read_json(path)?;
    if measurement["probe"] != probe {
        return Err(Problem(
            "stale_measurement",
            "stale or unrelated measurement".into(),
        ));
    }
    let actual = field(&measurement, "color")?;
    color(expected)?;
    color(actual)?;
    out["actual"] = json!(actual);
    if actual.eq_ignore_ascii_case(expected) {
        out["status"] = json!("match");
    } else if exception_valid(&target["exception"], c, expected, actual, snapshot.day) {
        out["status"] = json!("exception");
        out["exception"] = target["exception"].clone();
    } else {
        out["status"] = json!("drift");
        out["reason"] = json!("mockup color differs from theme default");
        out["issue"] = json!("color_drift");
    }
    Ok(out)
}
