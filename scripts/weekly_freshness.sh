#!/bin/bash
# SPDX-FileCopyrightText: 2026 Tyrone Ross, Jr <46267523+tyroneross@users.noreply.github.com>
# SPDX-License-Identifier: Apache-2.0
#
# Weekly freshness check: agent-hooks compatibility records, routing-index
# routes (routing.json `reviewed.on`) and language-server readiness.
# Read-only: reports stale evidence and host-version drift, never writes the
# registry or any config, never uses the network. Always exits 0 so a calling
# job keeps running; read the printed summary (or the JSON lines) instead.
#
# Usage: scripts/weekly_freshness.sh [path/to/rosslabs-lsp]
# Default binary: `rosslabs-lsp` on PATH. Default registry: the one built into
# the binary, so reinstall after a registry change before trusting the result.
set -u

STALE_DAYS=30
ROUTE_STALE_DAYS=90
SECTION="agent-hooks"
BIN="${1:-rosslabs-lsp}"

if ! command -v "$BIN" >/dev/null 2>&1; then
  echo "$(date '+%F %T') weekly-freshness: $BIN not found; skipped"
  exit 0
fi

# stdout is JSON; stderr is kept apart so a warning never corrupts it.
err_file=$(mktemp "${TMPDIR:-/tmp}/weekly-freshness.XXXXXX") || exit 0
trap 'rm -f "$err_file" "$err_file".*.json "$err_file".*.err' EXIT

# Each check runs on its own: one failure is reported with its own error and
# never hides or fakes the others. Each check's output sits beside $err_file
# ($err_file.NAME.json / .err) and goes with it on exit.
work=$err_file
check() {  # check NAME CMD...  -> $work/NAME.json, or $work/NAME.err on failure
  local name=$1
  shift
  if ! "$@" >"$work.$name.json" 2>"$err_file"; then
    head -c 2000 "$err_file" | tr '\n' ' ' >"$work.$name.err"
    echo "$(date '+%F %T') weekly-freshness: $name failed: $(cat "$work.$name.err")"
  fi
}
check compat "$BIN" compat --stale-days "$STALE_DAYS" --section "$SECTION"
check drift "$BIN" hooks doctor --drift --json
check routes "$BIN" route --stale-days "$ROUTE_STALE_DAYS"
check doctor "$BIN" doctor

summary=$(/usr/bin/python3 -I - "$work" 2>&1 <<'PY'
import json, os, sys

work = sys.argv[1]

def load(name):
    err = work + "." + name + ".err"
    if os.path.exists(err):
        return None, "not checked (" + open(err).read().strip()[:200] + ")"
    try:
        with open(work + "." + name + ".json") as f:
            return json.load(f), None
    except (OSError, ValueError) as e:
        return None, "not checked (unreadable output: %s)" % e

parts, extra = [], []
s, err = load("compat")
if not err and not (isinstance(s, dict) and isinstance(s.get("records"), list)):
    err = "not checked (no records list in output)"
if err:
    parts.append("compat records: " + err)
else:
    # Superseded records are history: count only the current ones.
    current = [r for r in s["records"] if not r.get("superseded_by")]
    stale = [r["id"] for r in current if r.get("freshness", {}).get("stale")]
    parts.append("stale %d/%d current records (>%s days)" % (len(stale), len(current), s.get("stale_days", "?")))
d, err = load("drift")
if not err and not (isinstance(d, dict) and isinstance(d.get("hosts"), list)):
    err = "not checked (no hosts list in output)"
if err:
    parts.append("host drift: " + err)
else:
    drift = [h for h in d["hosts"] if h.get("status") == "drift"]
    parts.append("drift %d host(s)" % len(drift))
    for h in drift:
        extra.append("%s installed %s vs %s: refresh %s" % (
            h["id"], h["installed"], ",".join(h["observed_versions"]), " ".join(h["reverify"])))
r, err = load("routes")
if not err and not (isinstance(r, dict) and isinstance(r.get("stale"), list)
                    and all(isinstance(x, dict) and isinstance(x.get("id"), str) for x in r["stale"])
                    and isinstance(r.get("total"), int) and "stale_days" in r
                    and isinstance(r.get("unverified", []), list)):
    err = "not checked (no stale list and total in output)"
if err:
    parts.append("routes: " + err)
else:
    parts.append("stale routes %d/%d (>%s days)%s" % (len(r["stale"]), r["total"], r["stale_days"],
        (": " + ",".join(x["id"] for x in r["stale"])) if r["stale"] else ""))
    if r.get("unverified"):
        parts.append("unverified routes %d/%d" % (len(r["unverified"]), r["total"]))
dr, err = load("doctor")
servers = dr.get("servers") if isinstance(dr, dict) else None
if err or not servers:
    parts.append("servers: " + (err or "not checked (doctor listed no servers)"))
else:
    down = [x.get("language", "?") for x in servers if not x.get("ready")]
    parts.append("servers not ready: %s" % (",".join(down) if down else "none"))
print("; ".join(parts + extra))
PY
) || summary="could not summarise: $summary"

echo "$(date '+%F %T') weekly-freshness: $summary"
exit 0
