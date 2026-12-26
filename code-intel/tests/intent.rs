// SPDX-License-Identifier: Apache-2.0
//! Exercise the public CLI against disposable sources, without a running server.
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lsp-intent-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let f = Self(dir);
        f.write(
            "tokens.json",
            r##"{"themes":{"light":{"muted":"#123456"}}}"##,
        );
        f.write("panel.html", "<input id=field>");
        f.write("contract.json", r#"{"subject":"panel","rules":[{"kind":"key.escape","expected":"closed","source":"component"}]}"#);
        f
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap()
    }
    fn run(&self, mapping: &Value, checks: Value, measurement: Option<Value>, exit: i32) -> Value {
        self.write("mapping.json", &mapping.to_string());
        self.write(
            "brief.json",
            &json!({"schema":"rosslabs-designer.design-brief","version":1,"intent_checks":checks,"goal":"Open the panel"})
                .to_string(),
        );
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rosslabs-lsp"));
        cmd.current_dir(&self.0)
            .args(["intent", ".", "mapping.json", "brief.json"]);
        if let Some(m) = measurement {
            self.write("measurement.json", &m.to_string());
            cmd.arg("measurement.json");
        }
        let output = cmd.output().unwrap();
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(exit), "{result}");
        assert_eq!(result["dependency_record"]["version"], 1, "{result}");
        result
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn legacy() -> (Value, Value) {
    (
        json!({"tokens":"tokens.json","declarations":"def.rs","subjects":{"field":{"rust":"field.rs","key":"input","html":"panel.html","selector":"#field","theme":"light"}},"roles":{"color.text.muted":{"key":"muted","variant":"Muted"}}}),
        json!([{"subject":"field","role":"color.text.muted","theme":"light","kind":"placeholder.color"}]),
    )
}

#[test]
fn missing_is_a_complete_watch_set_and_recovery_preserves_the_probe() {
    let f = Fixture::new();
    let (m, c) = legacy();
    let missing = f.run(&m, c.clone(), None, 2);
    assert_eq!(missing["issue"], "source_missing");
    assert_eq!(missing["dependency_record"]["discovery"], "complete");
    assert_eq!(
        missing["dependencies"],
        json!(["tokens.json", "def.rs", "field.rs", "panel.html"])
    );
    assert_eq!(missing["dependency_record"]["entries"][1]["present"], false);
    assert_eq!(
        missing["dependency_record"]["entries"][1]["sha256"],
        Value::Null
    );
    f.write("def.rs", r#"Self::Muted => "muted","#);
    f.write(
        "field.rs",
        ".key(\"input\")\n.placeholder(\"Search\", kit.colour(Colour::Muted))\n;",
    );
    let req = f.run(&m, c.clone(), None, 2);
    assert_eq!(req["issue"], "measurement_required");
    let result = f.run(
        &m,
        c,
        Some(json!({"probe":req["probe"],"color":"#123456"})),
        0,
    );
    assert_eq!(result["dependency_record"], req["dependency_record"]);
    assert_eq!(result["status"], "match");
}
#[test]
fn broken_mapping_does_not_drop_other_known_paths() {
    let f = Fixture::new();
    let (mut m, c) = legacy();
    m["subjects"] = json!({});
    let result = f.run(&m, c, None, 2);
    assert_eq!(result["dependency_record"]["discovery"], "partial");
    assert_eq!(result["dependencies"], json!(["tokens.json", "def.rs"]));
}

#[test]
fn escapes_are_not_subscribed_even_if_the_file_is_missing() {
    let f = Fixture::new();
    let (mut m, c) = legacy();
    let mut names = vec!["../missing", "/missing"];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("..", f.0.join("outside")).unwrap();
        std::os::unix::fs::symlink(".", f.0.join("inside")).unwrap();
        std::os::unix::fs::symlink("tokens.json", f.0.join("alias")).unwrap();
        names.extend(["outside/missing", "inside/missing", "alias"]);
    }
    for name in names {
        m["subjects"]["field"]["rust"] = json!(name);
        let result = f.run(&m, c.clone(), None, 2);
        assert_eq!(result["issue"], "path_escape");
        assert_eq!(result["dependency_record"]["discovery"], "partial");
        assert_eq!(
            result["dependencies"],
            json!(["tokens.json", "def.rs", "panel.html"])
        );
    }
}

fn panel() -> (Value, Value) {
    (
        json!({"format":"search-panel.v1","contract":"contract.json","tokens":"tokens.json",
            "subjects":{"panel":{"html":"panel.html","theme":"light","selector":"#panel","input":"#field","trigger":"#open"}},
            "roles":{"color.text.muted":{"key":"muted"}}}),
        json!([
            {"kind":"shortcut.open","subject":"panel","theme":"light","source":"request","required":true,"expected":"Meta+k","why":"Directly requested."},
            {"kind":"key.escape","subject":"panel","theme":"light","source":"component","required":true,"expected":"closed","why":"Close the dialog."}
        ]),
    )
}

#[test]
fn panel_checks_require_each_observation_and_the_same_inputs() {
    let f = Fixture::new();
    let (m, c) = panel();
    let request = f.run(&m, c.clone(), None, 2);
    assert_eq!(request["issue"], "measurement_required");
    let mut receipt = json!({"probe":request["probe"],"actual":{"shortcut.open":"Meta+k"}});
    let incomplete = f.run(&m, c.clone(), Some(receipt.clone()), 2);
    assert_eq!(incomplete["checks"][0]["status"], "match");
    assert_eq!(incomplete["checks"][1]["status"], "unverified");
    receipt["actual"]["key.escape"] = json!("open");
    let drift = f.run(&m, c.clone(), Some(receipt.clone()), 1);
    assert_eq!(drift["checks"][1]["status"], "drift");
    receipt["actual"]["key.escape"] = json!("closed");
    let matched = f.run(&m, c.clone(), Some(receipt.clone()), 0);
    assert_eq!(matched["checks"][1]["status"], "match");
    let mut changed = c.clone();
    changed[0]["expected"] = json!("Control+k");
    assert_eq!(
        f.run(&m, changed, Some(receipt.clone()), 2)["issue"],
        "stale_measurement"
    );
    let contract = fs::read_to_string(f.0.join("contract.json")).unwrap();
    f.write("contract.json", &format!(" {contract}"));
    assert_eq!(f.run(&m, c, Some(receipt), 2)["issue"], "stale_measurement");
}

#[test]
fn omitted_duplicate_and_unbacked_checks_cannot_pass() {
    let f = Fixture::new();
    let (m, c) = panel();
    assert_eq!(
        f.run(&m, json!([]), None, 2)["dependency_record"]["discovery"],
        "partial"
    );
    assert_eq!(f.run(&m, json!([c[0]]), None, 2)["issue"], "missing_check");
    assert_eq!(f.run(&m, json!([c[1]]), None, 2)["issue"], "missing_check");
    assert_eq!(
        f.run(&m, json!([c[0], c[1], c[1]]), None, 2)["issue"],
        "ambiguous"
    );
    let mut wrong = c.clone();
    wrong[1]["source"] = json!("owner");
    assert_eq!(f.run(&m, wrong, None, 2)["issue"], "contract_mismatch");
    let mut unsupported = c.clone();
    unsupported[0]["expected"] = json!("Alt+h");
    assert_eq!(f.run(&m, unsupported, None, 2)["issue"], "unsupported");
}

#[test]
fn precedence_and_roles_resolve_before_observation() {
    let f = Fixture::new();
    let (m, mut c) = panel();
    f.write(
        "contract.json",
        &json!({"subject":"panel","rules":[
            {"kind":"key.escape","source":"component","expected":"closed"},
            {"kind":"focus.initial","source":"app","expected":"#other"},
            {"kind":"focus.initial","source":"owner","expected":"#field"},
            {"kind":"focus.restore","source":"component","expected":"#open"},
            {"kind":"placeholder.color","source":"app","role":"color.text.muted"},
            {"kind":"motion.reduced","source":"designer","expected":"none"}
        ]})
        .to_string(),
    );
    f.write(
        "tokens.json",
        r##"{"themes":{"light":{"muted":"#ABcDeF"}}}"##,
    );
    let rows = c.as_array_mut().unwrap();
    for (kind, source, expected) in [
        ("focus.initial", "owner", "#field"),
        ("focus.restore", "component", "#open"),
        ("placeholder.color", "app", "color.text.muted"),
        ("motion.reduced", "designer", "none"),
    ] {
        let mut row = json!({"kind":kind,"source":source,"required":source!="designer","subject":"panel","theme":"light","why":"Test contract"});
        row[if kind == "placeholder.color" {
            "role"
        } else {
            "expected"
        }] = json!(expected);
        rows.push(row);
    }
    let request = f.run(&m, c.clone(), None, 2);
    assert_eq!(request["checks"][4]["expected"], "#abcdef");
    let receipt = json!({"probe":request["probe"],"actual":{"shortcut.open":"Meta+k","key.escape":"closed",
        "focus.initial":"#field","focus.restore":"#open","placeholder.color":"#abCDEF","motion.reduced":"animating"}});
    let observed = f.run(&m, c.clone(), Some(receipt), 0);
    assert_eq!(observed["status"], "match");
    assert_eq!(observed["checks"][4]["actual"], "#abcdef");
    assert_eq!(observed["checks"][4]["status"], "match");
    assert_eq!(observed["checks"][5]["required"], false);
    assert_eq!(observed["checks"][5]["status"], "drift");
    c[5]["required"] = json!(true);
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "invalid_input");
    c[2]["source"] = json!("app");
    assert_eq!(f.run(&m, c, None, 2)["issue"], "contract_mismatch");
}

#[test]
fn malformed_input_still_has_wire_identity() {
    let f = Fixture::new();
    f.write("mapping.json", "{");
    f.write("brief.json", "{}");
    let output = Command::new(env!("CARGO_BIN_EXE_rosslabs-lsp"))
        .current_dir(&f.0)
        .args(["intent", ".", "mapping.json", "brief.json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["issue"], "invalid_json");
    let record = &result["dependency_record"];
    assert_eq!(record["discovery"], "partial");
    assert_eq!(record["entries"], json!([]));
    for key in ["mapping_sha256", "brief_sha256", "dictionary_sha256"] {
        assert_eq!(record[key].as_str().unwrap().len(), 64);
    }
}

#[test]
fn explicit_owner_shortcut_conflicts_need_review() {
    let f = Fixture::new();
    let (m, mut c) = panel();
    f.write("contract.json",r#"{"subject":"panel","rules":[{"kind":"shortcut.open","source":"owner","expected":"Meta+p"}]}"#);
    let conflict = f.run(&m, json!([c[0]]), None, 2);
    assert_eq!(conflict["issue"], "owner_conflict");
    assert_eq!(conflict["status"], "unverified");
    c[0]["expected"] = json!("Meta+p");
    assert_eq!(
        f.run(&m, json!([c[0]]), None, 2)["issue"],
        "measurement_required"
    );
    c[0]["source"] = json!("owner");
    assert_eq!(f.run(&m, json!([c[0]]), None, 2)["issue"], "missing_check");
}

#[test]
fn unsupported_proposals_are_unverified_without_blocking_the_request() {
    let f = Fixture::new();
    let (m, mut c) = panel();
    c.as_array_mut().unwrap().push(
        json!({"kind":"novel.animation","source":"designer","required":false,
       "subject":"panel","theme":"light","expected":"slide","why":"proposal"}),
    );
    let request = f.run(&m, c.clone(), None, 2);
    assert_eq!(request["issue"], "measurement_required");
    let receipt = json!({"probe":request["probe"],"actual":{"shortcut.open":"Meta+k","key.escape":"closed","novel.animation":"slide"}});
    let result = f.run(&m, c, Some(receipt), 0);
    assert_eq!(result["status"], "match");
    assert_eq!(result["checks"][2]["status"], "unverified");
    assert_eq!(result["checks"][2]["issue"], "unsupported");
}

fn no_contract(subject: &str) -> (Value, Value) {
    let (mut mapping, mut checks) = panel();
    mapping.as_object_mut().unwrap().remove("contract");
    mapping["subjects"] = json!({subject: mapping["subjects"]["panel"]});
    let rows = checks.as_array_mut().unwrap();
    rows.truncate(1);
    rows[0]["subject"] = json!(subject);
    rows[0]["theme"] = json!("mapped");
    for (kind, expected) in [
        ("focus.initial", "primary-input"),
        ("focus.restore", "previous-focus"),
        ("placeholder.color", "color.text.muted"),
        ("key.escape", "closed"),
        ("motion.reduced", "no-spatial-motion"),
    ] {
        let mut row = json!({"kind":kind,"source":"designer","required":false,"subject":subject,"theme":"mapped","why":"Shared behavior"});
        row[if kind == "placeholder.color" {
            "role"
        } else {
            "expected"
        }] = json!(expected);
        rows.push(row);
    }
    (mapping, checks)
}

#[test]
fn shared_defaults_bind_to_a_mapped_panel_without_a_contract() {
    let f = Fixture::new();
    fs::remove_file(f.0.join("contract.json")).unwrap();
    for subject in ["search.panel", "command.palette"] {
        let (mut m, c) = no_contract(subject);
        m["subjects"][subject]["origin"] = json!("#editor");
        let plan = f.run(&m, c.clone(), None, 2);
        assert_eq!(plan["issue"], "measurement_required");
        assert_eq!(plan["probe"]["origin"], "#editor");
        assert_eq!(plan["dependencies"], json!(["tokens.json", "panel.html"]));
        assert_eq!(plan["dependency_record"]["discovery"], "complete");
        let mut receipt = json!({"probe":plan["probe"],"previousFocus":"#editor",
            "actual":{"shortcut.open":"Meta+k","focus.initial":"#field","focus.restore":"#editor",
            "placeholder.color":"#123456","key.escape":"closed","motion.reduced":"none"}});
        for motion in ["none", "non-spatial"] {
            receipt["actual"]["motion.reduced"] = json!(motion);
            let result = f.run(&m, c.clone(), Some(receipt.clone()), 0);
            let rows = result["checks"].as_array().unwrap();
            assert_eq!(rows.len(), 6);
            assert!(rows.iter().all(|r| r["theme"] == "light"));
            assert_eq!(rows[1]["expected"], "#field");
            assert_eq!(rows[2]["expected"], "#editor");
            assert!(
                rows.iter()
                    .all(|r| r["status"] == "match" && r["actual"] == r["expected"]),
                "{rows:?}"
            );
        }
        receipt["actual"]["motion.reduced"] = json!("animated");
        receipt["actual"]["focus.restore"] = json!("#open");
        let drift = f.run(&m, c.clone(), Some(receipt.clone()), 0);
        assert_eq!(drift["checks"][2]["status"], "drift");
        assert_eq!(drift["checks"][5]["status"], "drift");
        receipt.as_object_mut().unwrap().remove("previousFocus");
        receipt["actual"]["motion.reduced"] = Value::Null;
        let missing = f.run(&m, c.clone(), Some(receipt), 0);
        assert_eq!(missing["checks"][2]["status"], "unverified");
        assert_eq!(missing["checks"][5]["status"], "unverified");
    }
}

#[test]
fn declared_contract_cannot_silently_fall_back_to_defaults() {
    let f = Fixture::new();
    let (mut m, mut c) = no_contract("search.panel");
    m["contract"] = Value::Null;
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "invalid_input");
    m["contract"] = json!("override.json");
    let missing = f.run(&m, c.clone(), None, 2);
    assert_eq!(missing["issue"], "source_missing");
    assert_eq!(
        missing["dependencies"],
        json!(["tokens.json", "override.json", "panel.html"])
    );
    f.write("override.json", "{");
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "source_invalid");
    f.write("override.json", r#"{"subject":"search.panel","rules":[{"kind":"motion.reduced","source":"owner","expected":"none"}]}"#);
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "contract_mismatch");
    c[5]["expected"] = json!("none");
    c[5]["source"] = json!("owner");
    c[5]["required"] = json!(true);
    let plan = f.run(&m, c.clone(), None, 2);
    let receipt = json!({"probe":plan["probe"],"actual":{"shortcut.open":"Meta+k","motion.reduced":"non-spatial"}});
    let result = f.run(&m, c, Some(receipt), 1);
    assert_eq!(result["checks"][5]["status"], "drift");
}

#[test]
fn mapped_theme_and_origin_respect_explicit_bindings_and_freshness() {
    let f = Fixture::new();
    let (mut m, mut c) = no_contract("search.panel");
    f.write(
        "tokens.json",
        r##"{"themes":{"dark":{"muted":"#f0f0f0"}}}"##,
    );
    m["subjects"]["search.panel"]["theme"] = json!("dark");
    let plan = f.run(&m, c.clone(), None, 2);
    assert_eq!(plan["issue"], "measurement_required");
    assert_eq!(plan["checks"][3]["expected"], "#f0f0f0");
    assert_eq!(plan["checks"][3]["theme"], "dark");
    assert!(plan["probe"].get("origin").is_none());

    m["subjects"]["search.panel"]["origin"] = json!(" ");
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "invalid_input");
    m["subjects"]["search.panel"]["origin"] = json!("#editor");
    let old = json!({"probe":plan["probe"],"actual":{"shortcut.open":"Meta+k"}});
    assert_eq!(
        f.run(&m, c.clone(), Some(old), 2)["issue"],
        "stale_measurement"
    );
    c[0]["theme"] = json!("light");
    assert_eq!(f.run(&m, c.clone(), None, 2)["issue"], "ambiguous");
    c[0]["theme"] = json!("mapped");
    c[1]["source"] = json!("app");
    c[1]["required"] = json!(true);
    assert_eq!(f.run(&m, c, None, 2)["issue"], "unmapped");
}

#[test]
fn native_receipts_require_the_same_source_and_token_asset() {
    let f = Fixture::new();
    let (mut map, checks) = no_contract("search.panel");
    map["format"] = json!("native-panel.v1");
    map["tokenSource"] = json!("asset.json");
    map["subjects"]["search.panel"] = json!({
        "source":"Search.swift","theme":"light","selector":"Search",
        "input":"Query","trigger":"Find"
    });
    f.write("Search.swift", "struct Search {}");
    f.write("asset.json", "{}");
    let plan = f.run(&map, checks.clone(), None, 2);
    assert_eq!(plan["probe"]["platform"], "native");
    let m =
        json!({"probe":plan["probe"],"actual":{"shortcut.open":"closed","focus.initial":"Query"}});
    let result = f.run(&map, checks.clone(), Some(m.clone()), 1);
    assert_eq!(result["checks"][0]["status"], "drift");
    assert_eq!(result["checks"][1]["status"], "match");
    assert_eq!(result["checks"][2]["status"], "unverified");
    f.write("asset.json", r#"{"updated":true}"#);
    assert_eq!(
        f.run(&map, checks, Some(m), 2)["issue"],
        "stale_measurement"
    );
}

#[test]
fn contract_is_planned_once_and_implementation_digests_are_separate() {
    let f = Fixture::new();
    let (m, mut checks) = no_contract("command.palette");
    checks[0]["expected"] = json!("Meta+Shift+k");
    checks[4]["source"] = json!("request");
    checks[4]["required"] = json!(true);
    let before = f.run(&m, checks.clone(), None, 2);
    let contract = &before["contract"];
    assert_eq!(contract["schema"], "rosslabs.ui-contract.v1");
    assert_eq!(contract["inputs"][0], "mapping.json");
    assert_eq!(contract["checks"][0]["id"], "command.palette.shortcut.open");
    assert_eq!(contract["checks"][4]["source"], "request");
    assert!(contract["checks"][0].get("actual").is_none());
    f.write("panel.html", "changed");
    let after = f.run(&m, checks.clone(), None, 2);
    assert_eq!(contract, &after["contract"]);
    assert_ne!(before["probe"]["identity"], after["probe"]["identity"]);
    let measured=f.run(&m,checks,Some(json!({"probe":after["probe"],"actual":{"shortcut.open":"Meta+Shift+k","key.escape":"closed"}})),0);
    assert!(measured.get("contract").is_none());
}

#[test]
fn vocabulary_pins_and_shortcut_conflicts_fail_closed() {
    use sha2::{Digest, Sha256};
    let f = Fixture::new();
    let (mut m, checks) = no_contract("command.palette");
    for (version, bytes) in [
        (
            0,
            include_str!("../../vocabulary/design-tokens/history/v0.json"),
        ),
        (
            1,
            include_str!("../../vocabulary/design-tokens/dictionary.json"),
        ),
    ] {
        let hash = format!("{:x}", Sha256::digest(bytes));
        m["vocabulary"] = json!({"version":version,"sha256":hash});
        assert_eq!(
            f.run(&m, checks.clone(), None, 2)["contract"]["dictionary_sha256"],
            hash
        );
        m["vocabulary"]["sha256"] = json!("wrong");
        assert_eq!(
            f.run(&m, checks.clone(), None, 2)["issue"],
            "vocabulary_mismatch"
        );
    }
    m["vocabulary"]["version"] = json!(2);
    assert_eq!(
        f.run(&m, checks.clone(), None, 2)["issue"],
        "unsupported_vocabulary"
    );
    m.as_object_mut().unwrap().remove("vocabulary");
    m["subjects"]["command.palette"]["shortcut"] = json!("Meta+Shift+k");
    assert_eq!(f.run(&m, checks, None, 2)["issue"], "shortcut_conflict");
}

#[test]
fn unresolved_and_malformed_clauses_cannot_earn_a_plan() {
    let f = Fixture::new();
    let (m, c) = no_contract("search.panel");
    f.write("mapping.json", &m.to_string());
    for invalid in [json!(["save a draft"]), json!("")] {
        f.write(
            "brief.json",
            &json!({"schema":"rosslabs-designer.design-brief","version":1,
            "goal":"Open and save","intent_checks":c,"intent_unresolved":invalid})
            .to_string(),
        );
        let output = Command::new(env!("CARGO_BIN_EXE_rosslabs-lsp"))
            .current_dir(&f.0)
            .args(["intent", ".", "mapping.json", "brief.json"])
            .output()
            .unwrap();
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["issue"], "unresolved_intent");
        assert!(result.get("contract").is_none());
    }
}

#[test]
fn focus_origin_and_external_styles_are_part_of_the_probe() {
    let f = Fixture::new();
    let (mut m, c) = no_contract("search.panel");
    m["subjects"]["search.panel"]["css"] = json!("panel.css");
    f.write("panel.css", "a{}");
    let initial = f.run(&m, c.clone(), None, 2);
    let r = json!({"probe":initial["probe"],"previousFocus":"#other","actual":{"focus.restore":"#other"}});
    assert_eq!(
        f.run(&m, c.clone(), Some(r.clone()), 2)["issue"],
        "wrong_origin"
    );
    f.write("panel.css", "b{}");
    assert_eq!(
        f.run(&m, c.clone(), Some(r), 2)["issue"],
        "stale_measurement"
    );
    m["target"] = json!("macos");
    assert_eq!(f.run(&m, c, None, 2)["issue"], "invalid_input");
}

#[test]
fn app_shortcut_is_authoritative_only_when_bound() {
    let f = Fixture::new();
    let (mut m, mut checks) = no_contract("command.palette");
    checks[0]["source"] = json!("app");
    let absent = f.run(&m, checks.clone(), None, 2);
    assert!(absent.get("contract").is_none());
    m["subjects"]["command.palette"]["shortcut"] = json!("Meta+Shift+k");
    assert_eq!(
        f.run(&m, checks.clone(), None, 2)["issue"],
        "shortcut_conflict"
    );
    checks[0]["expected"] = json!("Meta+Shift+k");
    let before = f.run(&m, checks.clone(), None, 2);
    assert_eq!(before["contract"]["checks"][0]["source"], "app");
    let measured = f.run(
        &m,
        checks,
        Some(json!({"probe":before["probe"],"actual":{"shortcut.open":"Meta+Shift+k"}})),
        0,
    );
    assert_eq!(measured["checks"][0]["status"], "match");
}
