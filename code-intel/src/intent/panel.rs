// SPDX-License-Identifier: Apache-2.0
//! Mapped keyboard panels. The host observes behavior; this module owns
//! contract precedence, expected values, dependency identity and comparison.
use super::{color, digest, field, read_json, Check, Problem, Snapshot};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

fn rank(rule: &Value) -> Check<u8> {
    match field(rule, "source")? {
        "owner" => Ok(3),
        "app" => Ok(2),
        "component" => Ok(1),
        "designer" => Ok(0),
        _ => Err("unknown contract source".into()),
    }
}
fn rules(contract: &Value) -> Check<BTreeMap<&str, &Value>> {
    let mut selected: BTreeMap<&str, &Value> = BTreeMap::new();
    let mut seen = HashSet::new();
    for rule in contract["rules"]
        .as_array()
        .ok_or("missing contract rules")?
    {
        let kind = field(rule, "kind")?;
        let priority = rank(rule)?;
        if !seen.insert((kind, priority)) {
            return Err(Problem(
                "ambiguous",
                format!("duplicate {kind} rule at one priority"),
            ));
        }
        if let Some(other) = selected.get(kind) {
            if rank(other)? > priority {
                continue;
            }
        }
        selected.insert(kind, rule);
    }
    Ok(selected)
}

fn expected<'a>(
    check: &'a Value,
    rule: Option<&Value>,
    target: &'a Value,
    map: &Value,
    tokens: &'a Value,
) -> Check<&'a str> {
    let kind = field(check, "kind")?;
    let source = field(check, "source")?;
    field(check, "why")?;
    if check["required"] != (source != "designer") {
        return Err("invalid requirement level".into());
    }
    if source == "request" {
        if !matches!(kind, "shortcut.open" | "key.escape") {
            return Err("unsupported request check".into());
        }
        if rule.is_some_and(|r| r["source"] == "owner" && r["expected"] != check["expected"]) {
            return Err(Problem(
                "owner_conflict",
                "requested behavior conflicts with owner decision".into(),
            ));
        }
    } else if let Some(rule) = rule {
        let binding = if kind == "placeholder.color" {
            "role"
        } else {
            "expected"
        };
        if rule["source"] != source || rule[binding] != check[binding] {
            return Err(Problem(
                "contract_mismatch",
                format!("wrong source or binding for {kind}"),
            ));
        }
    } else if kind == "shortcut.open" && source == "app" {
        // A mapped component can reuse its existing shortcut. Never accept an
        // app-sourced chord from the brief without a matching app binding.
        if field(target, "shortcut")? != field(check, "expected")? {
            return Err(Problem(
                "shortcut_conflict",
                "check the app shortcut mapping".into(),
            ));
        }
    } else if source != "designer" {
        return Err(Problem("unmapped", format!("no contract for {kind}")));
    }
    if kind == "placeholder.color" {
        let role = field(check, "role")?;
        super::check_role(map, role)?;
        let key = field(&map["roles"][role], "key")?;
        let value = field(&tokens["themes"][field(target, "theme")?], key)?;
        color(value)?;
        return Ok(value);
    }
    let value = field(check, "expected")?;
    if kind == "shortcut.open"
        && target.get("shortcut").is_some()
        && field(target, "shortcut")? != value
    {
        return Err(Problem(
            "shortcut_conflict",
            "requested shortcut differs from the app mapping, verify active bindings".into(),
        ));
    }
    let supported = match kind {
        "shortcut.open" => matches!(value, "Meta+k" | "Control+k" | "Meta+p" | "Meta+Shift+k"),
        "focus.initial" if value == "primary-input" => return field(target, "input"),
        "focus.initial" => target["input"] == value,
        "key.escape" => value == "closed",
        "focus.restore" => value == "previous-focus" || target["trigger"] == value,
        "motion.reduced" => matches!(value, "none" | "no-spatial-motion"),
        _ => false,
    };
    if !supported {
        return Err(Problem(
            "unsupported",
            format!("unsupported {kind} = {value}"),
        ));
    }
    Ok(value)
}

pub(super) fn validate(
    snapshot: &mut Snapshot,
    root: &Path,
    map: &Value,
    checks: &[Value],
    measurement: Option<&str>,
) -> Check<Value> {
    let subject = field(&checks[0], "subject")?;
    let target = &map["subjects"][subject];
    // An omitted contract delegates to Designer. A declared one must still
    // participate in discovery, missing-file recovery, and the probe identity.
    let has_contract = map.get("contract").is_some();
    let mut sources = vec![(map, "tokens")];
    if has_contract {
        sources.push((map, "contract"));
    }
    let native = map["format"] == "native-panel.v1";
    let source_key = if native { "source" } else { "html" };
    sources.push((target, source_key));
    if native {
        // Bind the host's token export to the asset from which it was derived.
        sources.push((map, "tokenSource"));
    }
    if target.get("css").is_some() {
        sources.push((target, "css"));
    }
    if target.get("keymap").is_some() {
        sources.push((target, "keymap"));
    }
    let discovery = snapshot.collect(root, &sources);
    if target.is_null() {
        return Err(Problem("unmapped", "unmapped subject".into()));
    }
    discovery?;
    let contract;
    let mut remaining = if has_contract {
        contract = snapshot.json(field(map, "contract")?)?;
        if contract["subject"] != subject {
            return Err("wrong contract subject".into());
        }
        rules(&contract)?
    } else {
        BTreeMap::new()
    };
    if !checks
        .iter()
        .any(|c| c["kind"] == "shortcut.open" && (c["source"] == "request" || c["source"] == "app"))
    {
        return Err(Problem(
            "missing_check",
            "missing requested or mapped shortcut.open".into(),
        ));
    }
    let tokens = snapshot.json(field(map, "tokens")?)?;
    let source = field(target, source_key)?;
    let theme = field(target, "theme")?;
    let mut probe = json!({"file":source,"sha256":digest(snapshot.text(source)?),
        "selector":field(target,"selector")?,"input":field(target,"input")?,
        "trigger":field(target,"trigger")?,"theme":theme,
        "identity":digest(snapshot.record.to_string())});
    if native {
        probe["platform"] = json!("native");
    }
    if target.get("origin").is_some() {
        probe["origin"] = json!(field(target, "origin")?);
    }
    let receipt = measurement.map(read_json).transpose()?;
    if let Some(m) = &receipt {
        if m["probe"] != probe {
            return Err(Problem(
                "stale_measurement",
                "stale or unrelated measurement".into(),
            ));
        }
    }
    let mut seen = HashSet::new();
    let mut outcomes = Vec::new();
    let mut incomplete = false;
    let mut drift = false;
    for check in checks {
        let kind = field(check, "kind")?;
        if check["subject"] != subject
            || (check["theme"] != "mapped" && check["theme"] != theme)
            || !seen.insert(kind)
        {
            return Err(Problem(
                "ambiguous",
                format!("duplicate or mistargeted {kind}"),
            ));
        }
        let mut row = check.clone();
        row["theme"] = json!(theme);
        row["id"] = json!(format!("{subject}.{kind}"));
        let normalize = |value: &str| {
            if kind == "placeholder.color" {
                value.to_ascii_lowercase()
            } else {
                value.to_owned()
            }
        };
        let mut expected = match expected(check, remaining.remove(kind), target, map, &tokens) {
            Ok(value) => normalize(value),
            Err(Problem(issue, reason))
                if issue == "unsupported"
                    && check["source"] == "designer"
                    && check["required"] == false =>
            {
                row["status"] = json!("unverified");
                row["actual"] = Value::Null;
                row["issue"] = json!(issue);
                row["reason"] = json!(reason);
                outcomes.push(row);
                continue;
            }
            Err(e) => return Err(e),
        };
        // Restore the actual pre-open focus, which may differ from the
        // clickable trigger when the user opened the panel with a shortcut.
        if kind == "focus.restore" && expected == "previous-focus" {
            if let Some(origin) = receipt
                .as_ref()
                .and_then(|r| field(r, "previousFocus").ok())
            {
                let start = probe.get("origin").unwrap_or(&probe["trigger"]);
                if start != origin {
                    return Err(Problem(
                        "wrong_origin",
                        "capture focus from the planned starting control".into(),
                    ));
                }
                expected = origin.to_owned();
            } else {
                incomplete |= check["required"] == true;
                row["status"] = json!("unverified");
                row["actual"] = Value::Null;
                row["issue"] = json!("missing_previous_focus");
                outcomes.push(row);
                continue;
            }
        }
        let actual = receipt
            .as_ref()
            .and_then(|m| m["actual"].get(kind))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && (kind != "placeholder.color" || color(s).is_ok()))
            .and_then(|value| {
                // Preserve the raw observation in the receipt. The check uses
                // the accepted category only for this semantic expectation.
                if kind == "motion.reduced" && expected == "no-spatial-motion" {
                    match value {
                        "none" | "non-spatial" => Some(expected.clone()),
                        "animated" | "spatial" => Some(value.to_owned()),
                        _ => None,
                    }
                } else {
                    Some(normalize(value))
                }
            });
        let status = match &actual {
            None => "unverified",
            Some(a) if a == &expected => "match",
            Some(_) => "drift",
        };
        if check["required"] == true {
            incomplete |= status == "unverified";
            drift |= status == "drift";
        }
        row["status"] = json!(status);
        row["expected"] = json!(expected);
        row["actual"] = json!(actual);
        outcomes.push(row);
    }
    if let Some((kind, _)) = remaining
        .iter()
        .find(|(_, rule)| rule["source"] != "designer")
    {
        return Err(Problem("missing_check", format!("brief omitted {kind}")));
    }
    let mut out = json!({"subject":subject,"theme":theme,"checks":outcomes,"probe":probe,"native_runtime":"unverified"});
    let (status, issue, reason) = if receipt.is_none() {
        ("unverified", "measurement_required", "measurement required")
    } else if incomplete {
        (
            "unverified",
            "measurement_incomplete",
            "required observation missing or invalid",
        )
    } else if drift {
        (
            "drift",
            "behavior_drift",
            "required observation differs from intent",
        )
    } else {
        ("match", "", "")
    };
    out["status"] = json!(status);
    if !issue.is_empty() {
        out["issue"] = json!(issue);
        out["reason"] = json!(reason)
    }
    Ok(out)
}
