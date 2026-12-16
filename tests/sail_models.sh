#!/bin/bash
# tests/sail_models.sh — `orchestra models` against a local stub of Sail's API.
# Uses a temporary HOME and a private tmux socket; starts no agent.
set -euo pipefail
source "$(cd "$(dirname "$0")" && pwd)/lib/tmux-isolation.sh"
STUB=""
trap '[ -z "$STUB" ] || kill "$STUB" 2>/dev/null || true; orch_test_cleanup' EXIT
BIN="${BIN:-$(cd "$(dirname "$0")/.." && pwd)/tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
unset PI_CODING_AGENT_DIR SAIL_API_KEY ORCHESTRA_PROVIDER ORCHESTRA_MODEL

KEY=test-key-123
S="$HOME/stub"
MODELS="$HOME/.pi/agent/models.json"
mkdir -p "$S" "$HOME/.pi/agent" "$HOME/.orchestra"
echo "SAIL_API_KEY=$KEY" > "$HOME/.orchestra/env"

# The stub: GET /v1/models returns reply.json. It writes its port to `port`
# and the arguments of every curl running during a request to `curl-args`.
cat > "$S/stub.py" <<'PY'
import glob, http.server, os, sys
d, key = sys.argv[1], sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(d + "/curl-args", "a") as out:
            for p in glob.glob("/proc/[0-9]*/cmdline"):
                try:
                    args = open(p, "rb").read().decode(errors="replace").split("\0")
                except OSError:
                    continue
                if os.path.basename(args[0]) == "curl":
                    out.write(" ".join(args) + "\n")
        ok = self.headers.get("Authorization") == "Bearer " + key
        code = 404 if self.path != "/v1/models" else 200 if ok else 401
        body = open(d + "/reply.json", "rb").read() if code == 200 else b"{}"
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
with open(d + "/port.tmp", "w") as f:
    f.write(str(s.server_port))
os.rename(d + "/port.tmp", d + "/port")
s.serve_forever()
PY
python3 "$S/stub.py" "$S" "$KEY" & STUB=$!
for _ in $(seq 100); do [ -s "$S/port" ] && break; sleep 0.1; done
[ -s "$S/port" ] || { echo "the stub server did not start"; exit 1; }

python3 - "$S/reply.json" <<'PY'
import json, sys
def m(id):
    return {"id": id, "object": "model", "context_length": 200000, "max_completion_tokens": 64000,
            "input_modalities": ["text", "image", "video"], "reasoning": {"default_enabled": True},
            "supports_tools": True, "service_tiers": ["asap"],
            "pricing_usd_per_million_tokens": {"asap": {"input": 0.9, "output": 2.7, "cached_input": 0.03}}}
json.dump({"object": "list", "data": [m("old/Model"), m("new/Model")]}, open(sys.argv[1], "w"))
PY
cat > "$MODELS" <<JSON
{
  "providers": {
    "vllm": { "baseUrl": "http://localhost:1/v1", "apiKey": "none", "models": [{ "id": "z", "name": "Z" }] },
    "sail": {
      "baseUrl": "http://127.0.0.1:$(cat "$S/port")/v1",
      "apiKey": "!printf %s \"\$SAIL_API_KEY\"",
      "headers": { "X-Sail-Service-Tier": "asap" },
      "models": [{ "id": "old/Model", "name": "Old by hand" }]
    }
  }
}
JSON
cp "$MODELS" "$S/before.json"

PASS=0; FAIL=0; ALL=""; OUT=""; CODE=0
check() { if grep -qF -- "$3" <<<"$2"; then PASS=$((PASS+1)); echo "  PASS: $1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1"; head -20 <<<"$2"; fi; }
same() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1 (got '$2', want '$3')"; fi; }
run() { CODE=0; OUT=$("$BIN" models "$@" 2>&1) || CODE=$?; ALL+="$OUT"$'\n'; }
sum() { sha256sum < "$1"; }
pick() { python3 -c 'import json,sys; print(json.dumps(eval(sys.argv[2], {"p": json.load(open(sys.argv[1]))["providers"]})))' "$1" "$2"; }

run
check "never checked at first" "$OUT" "Last checked: never"
run refresh --dry-run
check "dry run lists the new model" "$OUT" "+ new/Model"
check "dry run says so" "$OUT" "Nothing was written."
same "dry run leaves the file" "$(sum "$MODELS")" "$(sum "$S/before.json")"
run refresh
same "refresh succeeds" "$CODE" 0
check "refresh lists the new model" "$OUT" "+ new/Model"
same "refresh adds it" "$(pick "$MODELS" '[m["id"] for m in p["sail"]["models"]]')" '["old/Model", "new/Model"]'
same "hand-written name kept" "$(pick "$MODELS" 'p["sail"]["models"][0]["name"]')" '"Old by hand"'
same "other provider unchanged" "$(pick "$MODELS" 'p["vllm"]')" "$(pick "$S/before.json" 'p["vllm"]')"
same "backup is the old file" "$(sum "$MODELS.orchestra-backup")" "$(sum "$S/before.json")"
run refresh
check "second refresh changes nothing" "$OUT" "No changes."
run
check "last check shown" "$OUT" "Last checked: 2"
check "synced models counted" "$OUT" "Models from Sail: 2"

AFTER=$(sum "$MODELS")
echo "SAIL_API_KEY=wrong" > "$HOME/.orchestra/env"
run refresh
same "wrong key exits 1" "$CODE" 1
check "wrong key is reported" "$OUT" "Sail request failed"
same "wrong key leaves the file" "$(sum "$MODELS")" "$AFTER"
run
check "last error shown" "$OUT" "Last error: Sail request failed"
run nonsense
same "unknown argument exits 1" "$CODE" 1
check "unknown argument shows the usage" "$OUT" "usage: orchestra models"

check "curl's arguments were recorded" "$(cat "$S/curl-args")" "/v1/models"
same "key not in curl's arguments" "$(grep -c "$KEY" "$S/curl-args" || true)" 0
same "key in no output" "$(grep -c "$KEY" <<<"$ALL" || true)" 0
same "key in no orchestra file" "$(grep -rl --exclude=env "$KEY" "$HOME/.orchestra" || true)" ""
echo "sail_models: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
