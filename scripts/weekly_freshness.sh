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
trap 'rm -f "$err_file"' EXIT

if ! stale_json=$("$BIN" compat --stale-days "$STALE_DAYS" --section "$SECTION" 2>"$err_file"); then
  echo "$(date '+%F %T') weekly-freshness: compat failed: $(head -c 2000 "$err_file")"
  exit 0
fi
if ! drift_json=$("$BIN" hooks doctor --drift --json 2>"$err_file"); then
  echo "$(date '+%F %T') weekly-freshness: hooks doctor --drift failed: $(head -c 2000 "$err_file")"
  exit 0
fi

if ! routes_json=$("$BIN" route --stale-days "$ROUTE_STALE_DAYS" 2>"$err_file"); then
  echo "$(date '+%F %T') weekly-freshness: route --stale-days failed: $(head -c 2000 "$err_file")"
  routes_json='{"stale":[],"total":0,"stale_days":0,"unavailable":true}'
fi
if ! doctor_json=$("$BIN" doctor 2>"$err_file"); then
  echo "$(date '+%F %T') weekly-freshness: doctor failed: $(head -c 2000 "$err_file")"
  doctor_json='{"servers":[]}'
fi

summary=$(STALE="$stale_json" DRIFT="$drift_json" ROUTES="$routes_json" DOCTOR="$doctor_json" /usr/bin/python3 -I -c '
import json, os
s = json.loads(os.environ["STALE"]); d = json.loads(os.environ["DRIFT"])
# Superseded records are history: count only the current ones.
current = [r for r in s["records"] if not r.get("superseded_by")]
stale = [r["id"] for r in current if r.get("freshness", {}).get("stale")]
drift = [h for h in d["hosts"] if h["status"] == "drift"]
parts = ["stale %d/%d current records (>%s days)" % (len(stale), len(current), s["stale_days"])]
parts.append("drift %d host(s)" % len(drift))
r = json.loads(os.environ["ROUTES"])
if r.get("unavailable"):
    parts.append("routes: not checked (binary has no route --stale-days; reinstall)")
else:
    parts.append("stale routes %d/%d (>%s days)%s" % (len(r["stale"]), r["total"], r["stale_days"],
        (": " + ",".join(x["id"] for x in r["stale"])) if r["stale"] else ""))
dr = json.loads(os.environ["DOCTOR"])
down = [x["language"] for x in dr.get("servers", []) if not x.get("ready")]
parts.append("servers not ready: %s" % (",".join(down) if down else "none"))
for h in drift:
    parts.append("%s installed %s vs %s: refresh %s" % (
        h["id"], h["installed"], ",".join(h["observed_versions"]), " ".join(h["reverify"])))
print("; ".join(parts))
' 2>&1) || summary="could not summarise: $summary"

echo "$(date '+%F %T') weekly-freshness: $summary"
exit 0
