#!/usr/bin/env bash
# Fake official agent CLIs for atr tests. Emits the JSON shapes seen on the hub host.
set -euo pipefail

KIND=$(basename "$0")
case "$KIND" in
  claude) VER="${ATR_FAKE_CLAUDE_VERSION:-2.1.287}" ;;
  grok) VER="${ATR_FAKE_GROK_VERSION:-1.0.52}" ;;
  cursor-agent) VER="${ATR_FAKE_CURSOR_VERSION:-2026.10.01-e373342}" ;;
  codex) VER="${ATR_FAKE_CODEX_VERSION:-0.162.1}" ;;
  opencode) VER="${ATR_FAKE_OPENCODE_VERSION:-1.0.132}" ;;
  gemini) VER="${ATR_FAKE_GEMINI_VERSION:-0.22.0}" ;;
  agy) VER="${ATR_FAKE_AGY_VERSION:-1.5.17}" ;;
  *) VER="0.0.0" ;;
esac

if [[ "${1:-}" == "--version" || "${1:-}" == "-V" || "${1:-}" == "-v" ]]; then
  echo "$KIND $VER"
  exit 0
fi

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
  echo "Usage: $KIND [options] [prompt]"
  echo "  -p, --print                  Print response and exit"
  if [[ "$KIND" == "claude" && "${ATR_FAKE_CLAUDE_EXCLUDE_DYNAMIC:-1}" == "1" ]]; then
    echo "  --exclude-dynamic-system-prompt-sections"
    echo "      Move per-machine sections from the system prompt into the first user message."
  fi
  exit 0
fi

if [[ "${1:-}" == "models" ]]; then
  # Live host-b shapes. Parser must take real ids and drop headers.
  if [[ "$KIND" == "grok" ]]; then
    cat <<'EOF'
You are logged in with grok.com.

Default model: grok-4.7

Available models:
  * grok-4.7 (default)
  - grok-4.7-build-fast
  - grok-4.6
  - grok-4.5
  - cline-pass-glm-5.2
  - cline-pass-deepseek-v4-pro
  - cline-pass-mimo-v2.5-pro
  - cline-pass-kimi-k3
  - cline-pass-qwen3.8-max
  - cline-pass-minimax-m3
  - cursor-composer-2.5
  - deepseek-v4-flash
  - cursor-claude-opus-5-5
  - cursor-gpt-5.6-sol
  - cursor-grok-4.7
EOF
    exit 0
  fi
  if [[ "$KIND" == "cursor-agent" || "$KIND" == "agent" ]]; then
    cat <<'EOF'
Available models

auto - Auto (default)
composer-2.5 - Composer 2.5
composer-2.5-fast - Composer 2.5 Fast
gpt-5.6-sol-high - GPT-5.6 Sol 1M High
EOF
    exit 0
  fi
  if [[ "$KIND" == "opencode" ]]; then
    echo "cursorapi/composer-2.5"
    echo "openai/gpt-5.6"
    echo "test-model"
    echo "test-model-2"
    exit 0
  fi
  echo "test-model"
  echo "test-model-2"
  exit 0
fi

if [[ "$KIND" == "opencode" && "${1:-}" == "auth" ]]; then
  echo "moonshotai"
  exit 0
fi

# Grok billing probe: `grok agent stdio` + initialize + `_x.ai/billing`.
# Use python3 -c so the JSON-RPC stream stays on stdin (a heredoc would consume it).
# Exit on stdin EOF before the delayed billing reply (real grok does this).
# initialize requires params.protocolVersion == 1 (else -32602).
if [[ "$KIND" == "grok" && "${1:-}" == "agent" && "${2:-}" == "stdio" ]]; then
  python3 -c '
import json, select, sys, time
sample = {"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-10-06T00:00:00Z","end":"2026-10-13T00:00:00Z"},"prepaidBalance":{"val":14032},"creditUsagePercent":1.0},"subscription_tier":"pro"}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        o = json.loads(line)
    except Exception:
        continue
    if o.get("method") == "initialize":
        params = o.get("params") or {}
        if params.get("protocolVersion") != 1:
            print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"error":{"code":-32602,"message":"missing protocolVersion"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"result":{}}), flush=True)
    if o.get("method") == "_x.ai/billing":
        time.sleep(0.35)
        r, _, _ = select.select([sys.stdin], [], [], 0)
        if r:
            extra = sys.stdin.readline()
            if extra == "":
                sys.exit(0)
        print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"result":sample}), flush=True)
        break
'
  exit 0
fi

# State (behaviour files, invocation log) lives in the `fake/` folder beside
# the harness `bin/` this script was copied into, or in $ATR_FAKE_DIR. There
# is no shared default: a copy with neither refuses to run, so a run can never
# write outside its test's temp dir (#229).
SELF_DIR=$(cd "$(dirname "$0")" && pwd)
if [[ -d "$SELF_DIR/../fake" ]]; then
  DIR=$(cd "$SELF_DIR/../fake" && pwd)
elif [[ -n "${ATR_FAKE_DIR:-}" ]]; then
  DIR="$ATR_FAKE_DIR"
  mkdir -p "$DIR"
else
  echo "fake-agent.sh: no $SELF_DIR/../fake and no ATR_FAKE_DIR; copy this script into <test temp dir>/bin and create <test temp dir>/fake" >&2
  exit 97
fi

# The edit modes change files in the current directory. That is only allowed
# inside a harness worktree (<test temp dir>/work/...). Side calls such as
# `grok usage <sid>` run from the test's own cwd, which is the developer's
# checkout: there an edit mode answers like `success` and writes nothing
# (#229: `edit_success` used to append `shadow-edit` to the real README.md).
in_harness_worktree() {
  case "$(pwd -P)/" in
    "$(cd "$SELF_DIR/.." && pwd -P)/work/"*) return 0 ;;
  esac
  return 1
}

if [[ "${ATR_SHADOW:-}" == "1" ]]; then
  {
    echo "ATR_SHADOW=${ATR_SHADOW}"
    echo "GH_TOKEN=${GH_TOKEN:-}"
    echo "GITHUB_TOKEN=${GITHUB_TOKEN:-}"
    echo "ATR_SHADOW_GH_TOKEN=${ATR_SHADOW_GH_TOKEN:-}"
  } > "$DIR/${KIND}.env"
fi

python3 - "$KIND" "$$" "$@" <<'PY' >>"$DIR/invocations.jsonl"
import json, sys
kind = sys.argv[1]
pid = int(sys.argv[2])
args = sys.argv[3:]
json.dump({"kind": kind, "pid": pid, "args": args}, sys.stdout)
sys.stdout.write("\n")
PY

# Plugin-mode grok run: `grok agent --plugin-dir <dir> ... stdio` (#625).
# atr sends initialize, session/new and session/prompt, one JSON line each.
# The prompt text goes to `grok.stdio_prompt` so a test can read what grok
# was asked; the answers are the shape `crate::grok_stdio` reads.
if [[ "$KIND" == "grok" && "${1:-}" == "agent" && "${2:-}" == "--plugin-dir" && "${!#}" == "stdio" ]]; then
  python3 -c '
import json, sys
out = sys.argv[1]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        o = json.loads(line)
    except Exception:
        continue
    m = o.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"result":{}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"result":{"sessionId":"fake-stdio-session"}}), flush=True)
    elif m == "session/prompt":
        with open(out, "w") as f:
            f.write((o.get("params") or {}).get("text") or "")
        print(json.dumps({"jsonrpc":"2.0","id":o.get("id"),"result":{"stopReason":"end_turn","_meta":{"totalTokens":7}}}), flush=True)
        break
' "$DIR/grok.stdio_prompt"
  exit 0
fi

# `grok usage <sid>`: what atr asks after every grok run that reported a
# session. It is a lookup, not a run: answer at once in the real shape (Grok
# Build 1.0.52), with the totals of the run above, whatever the behaviour
# file says. It used to fall through and sleep, hold or stall a second time,
# so a `success 5` task took ten seconds (#256).
if [[ "$KIND" == "grok" && "${1:-}" == "usage" ]]; then
  printf '{"sessionId":"%s","session":{"inputTokens":100,"outputTokens":12,"cachedReadTokens":90,"cacheCreationTokens":5,"costUsdTicks":40000000,"primaryModelId":"grok-4.7"}}\n' "${2:-}"
  exit 0
fi

# `agy usage [--json]`: read-only account quota lookup (never an agent turn).
# Tests can override stdout via `$DIR/agy.usage.json` and exit status via
# `$DIR/agy.usage.exit` (or stderr via `$DIR/agy.usage.stderr`).
if [[ "$KIND" == "agy" && "${1:-}" == "usage" ]]; then
  if [[ -f "$DIR/agy.usage.stderr" ]]; then
    cat "$DIR/agy.usage.stderr" >&2
  fi
  if [[ -f "$DIR/agy.usage.json" ]]; then
    cat "$DIR/agy.usage.json"
  elif [[ "${2:-}" == "--json" ]]; then
    cat <<'EOF'
{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t90%\t2099-12-21T14:43:20Z\nGemini Models\tFive Hour Limit Remaining\t73%\t2099-12-15T19:03:17Z\nClaude and GPT models\tWeekly Limit Remaining\t98%\t2099-12-18T09:40:13Z\nClaude and GPT models\tFive Hour Limit Remaining\t97%\t2099-12-15T21:18:24Z\n","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.90,"reset_time":"2099-12-21T14:43:20Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.73,"reset_time":"2099-12-15T19:03:17Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.98,"reset_time":"2099-12-18T09:40:13Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.97,"reset_time":"2099-12-15T21:18:24Z"}]}]}}}
EOF
  else
    cat <<'EOF'
Quota:
Gemini Models          Weekly Limit Remaining     90%  2099-12-21 14:43 +00
Gemini Models          Five Hour Limit Remaining  73%  2099-12-15 19:03 +00
Claude and GPT models  Weekly Limit Remaining     98%  2099-12-18 09:40 +00
Claude and GPT models  Five Hour Limit Remaining  97%  2099-12-15 21:18 +00
EOF
  fi
  if [[ -f "$DIR/agy.usage.exit" ]]; then
    exit "$(cat "$DIR/agy.usage.exit")"
  fi
  exit 0
fi

SESSION=""
MODEL=""
args=("$@")
i=0
while [[ $i -lt ${#args[@]} ]]; do
  a="${args[$i]}"
  if [[ "$a" == "--model" ]]; then
    MODEL="${args[$((i + 1))]:-}"
  fi
  if [[ "$a" == "--resume" || "$a" == "-r" || "$a" == "--session-id" || "$a" == "--session" || "$a" == "-s" || "$a" == "--conversation" ]]; then
    i=$((i + 1))
    SESSION="${args[$i]:-}"
  elif [[ "$a" == --session-id=* ]]; then
    SESSION="${a#--session-id=}"
  elif [[ "$a" == "resume" && $i -gt 0 && "${args[$((i-1))]}" == "exec" ]]; then
    i=$((i + 1))
    SESSION="${args[$i]:-}"
  fi
  i=$((i + 1))
done

BEH="success"
# Opt-in: a behaviour for one model only (`<kind>.behavior.<model>`).
if [[ -n "$MODEL" && -f "$DIR/${KIND}.behavior.${MODEL}" ]]; then
  BEH=$(cat "$DIR/${KIND}.behavior.${MODEL}")
elif [[ -f "$DIR/${KIND}.behavior" ]]; then
  BEH=$(cat "$DIR/${KIND}.behavior")
elif [[ -f "$DIR/behavior" ]]; then
  BEH=$(cat "$DIR/behavior")
fi
set -- $BEH
ACTION=${1:-success}
SLEEP=${2:-0}

# Opt-in: record each prompt read from stdin (tests that assert prompt text).
if [[ -f "$DIR/${KIND}.capture" ]]; then
  { cat; echo; echo "=====ATR-FAKE-END====="; } >> "$DIR/${KIND}.stdin"
fi

if [[ "$ACTION" == "hold_session" ]]; then
  # Like hold, but report a session id first (a resumable live turn).
  echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"${KIND}-hold-sid\"}"
  ACTION=hold
fi

if [[ "$ACTION" == "hold" ]]; then
  # Stay live until the test writes $DIR/${KIND}.release. Heartbeats keep the runner from stalling.
  python3 - "$DIR/${KIND}.release" <<'PY'
import os, sys, time
path = sys.argv[1]
deadline = time.time() + 60
while time.time() < deadline:
    if os.path.exists(path):
        break
    print('{"type":"system","subtype":"progress"}', flush=True)
    time.sleep(0.1)
else:
    sys.exit(2)
PY
elif [[ "$SLEEP" != "0" && -n "$SLEEP" && "$ACTION" != "stall" && "$ACTION" != "edit_stall" ]]; then
  # Keep the stream alive so the runner heartbeat does not fire mid-sleep.
  python3 - "$SLEEP" <<'PY'
import sys, time
total = float(sys.argv[1])
end = time.time() + total
while time.time() < end:
    print('{"type":"system","subtype":"progress"}', flush=True)
    time.sleep(min(0.15, max(0.05, end - time.time())))
PY
fi

sid="${SESSION:-${KIND}-sess-1}"

emit_success() {
  case "$KIND" in
    claude)
      echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
      echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1791968400,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0,"resetsAt":1791968400},"seven_day":{"utilization":0.03,"resetsAt":1792195200}}}}'
      cat <<EOF
{"type":"result","subtype":"success","is_error":false,"result":"done — noted issue 429 and the quota in AGENTS.md","session_id":"${sid}","total_cost_usd":0.0123,"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":800,"output_tokens":50}}
EOF
      ;;
    grok)
      # Real grok streaming-json sends the answer as text deltas (#400).
      echo '{"type":"text","data":"done"}'
      # Real grok repeats running totals; atr must store one row (last wins).
      echo '{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":12,"reasoning_tokens":3,"total_tokens":120}}'
      echo '{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":12,"reasoning_tokens":3,"total_tokens":120}}'
      cat <<EOF
{"text":"done","sessionId":"${sid}","usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":12,"reasoning_tokens":3,"total_tokens":120},"total_cost_usd":0.004}
EOF
      ;;
    cursor-agent)
      echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]},"usage":{"inputTokens":80,"outputTokens":40,"cacheReadTokens":400,"cacheWriteTokens":15}}'
      cat <<EOF
{"type":"result","subtype":"success","result":"done","session_id":"${sid}","usage":{"inputTokens":80,"outputTokens":40,"cacheReadTokens":400,"cacheWriteTokens":15}}
EOF
      ;;
    codex)
      echo "{\"type\":\"thread.started\",\"thread_id\":\"${sid}\"}"
      echo '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"done"}}'
      echo '{"type":"item.completed","usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30,"reasoning_output_tokens":8}}'
      echo '{"type":"turn.completed","usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30,"reasoning_output_tokens":8}}'
      ;;
    opencode)
      echo "{\"type\":\"step_start\",\"sessionID\":\"${sid}\",\"part\":{\"type\":\"step-start\"}}"
      cat <<EOF
{"type":"step_finish","sessionID":"${sid}","part":{"type":"step-finish","reason":"stop","tokens":{"input":50,"output":10,"reasoning":0,"cache":{"read":100,"write":5}}}}
EOF
      ;;
    agy)
      echo "{\"event\":\"init\",\"conversation_id\":\"${sid}\",\"init\":{\"cwd\":\"/wt\",\"permission_mode\":\"always-proceed\"}}"
      # Like agy 1.5 (#524): each finished model call carries its own usage
      # (input without cache reads); the result holds the running total of
      # the whole conversation, here as if an earlier run had come before.
      echo '{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"do"}}'
      echo '{"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","text_delta":"ne","usage":{"input_tokens":60,"output_tokens":30,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":90}}}'
      echo '{"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","text_delta":"\n","usage":{"input_tokens":20,"output_tokens":20,"thinking_tokens":0,"cache_read_tokens":20,"total_tokens":40}}}'
      cat <<EOF
{"event":"result","result":{"conversation_id":"${sid}","status":"SUCCESS","response":"done\n","num_turns":2,"usage":{"input_tokens":1080,"output_tokens":550,"thinking_tokens":0,"cache_read_tokens":520,"total_tokens":1630}}}
EOF
      ;;
    gemini)
      echo "{\"type\":\"init\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"session_id\":\"${sid}\",\"model\":\"gemini-2.5-pro\"}"
      echo '{"type":"message","timestamp":"t","role":"assistant","content":"done","delta":true}'
      cat <<EOF
{"type":"result","timestamp":"t","status":"success","session_id":"${sid}","stats":{"total_tokens":150,"input_tokens":100,"output_tokens":50,"cached":20,"input":100,"duration_ms":10,"tool_calls":0,"models":{"gemini-2.5-pro":{"tokens":{"prompt":100,"candidates":50,"total":150,"cached":20,"thoughts":0,"tool":0}}}}}
EOF
      ;;
    *)
      echo '{"type":"result","result":"ok"}'
      ;;
  esac
}

# atr lessons reflect run (its --json-schema names "lessons"): reply with
# $DIR/reflect.json when the test wrote one.
REFLECT=0
for a in "${args[@]}"; do
  if [[ "$a" == *'"lessons"'* ]]; then
    REFLECT=1
  fi
done
if [[ "$REFLECT" == "1" && -f "$DIR/reflect.json" ]]; then
  echo "reflect" >> "$DIR/reflect.calls"
  python3 - "$(cat "$DIR/reflect.json")" "$sid" <<'PY'
import json, sys
text, sid = sys.argv[1], sys.argv[2]
print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":text}]}}), flush=True)
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":text,"session_id":sid,"total_cost_usd":0.001,"usage":{"input_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":9}}), flush=True)
PY
  exit 0
fi

# atr planner run (its --json-schema names "subtasks"): reply with
# $DIR/plan.json when the test wrote one.
PLAN=0
for a in "${args[@]}"; do
  if [[ "$a" == *'"subtasks"'* ]]; then
    PLAN=1
  fi
done
if [[ "$PLAN" == "1" && -f "$DIR/plan.json" ]]; then
  python3 - "$(cat "$DIR/plan.json")" "$sid" <<'PY'
import json, sys
text, sid = sys.argv[1], sys.argv[2]
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":text,"text":text,"session_id":sid,"sessionId":sid,"total_cost_usd":0.001,"usage":{"input_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":9}}), flush=True)
PY
  exit 0
fi

case "$ACTION" in
  stall)
    # Real Grok only prints the session id on the final result. A killed
    # stall therefore has none unless atr passed --session-id itself.
    # Emit a session-less progress line so the heartbeat (not startup)
    # timeout fires and the generated --session-id can be resumed.
    if [[ "$KIND" != "grok" ]]; then
      echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"${sid}\"}"
    else
      echo '{"type":"system","subtype":"progress"}'
    fi
    # Child in its own session, like cursor-agent's shell tool.
    python3 - "$DIR/${KIND}.orphans" <<'PY' &
import os, sys, time
path = sys.argv[1]
pid = os.fork()
if pid == 0:
    os.setsid()
    with open(path, "a") as f:
        f.write(str(os.getpid()) + "\n")
        f.flush()
    time.sleep(600)
    os._exit(0)
# Stay alive so the setsid child is still in the CLI's process tree
# (cursor-agent does the same: the agent stays up while its shell runs).
time.sleep(600)
PY
    for _ in $(seq 1 40); do
      if [[ -s "$DIR/${KIND}.orphans" ]]; then
        break
      fi
      sleep 0.05
    done
    sleep 1000
    ;;
  edit_stall)
    in_harness_worktree || { emit_success; exit 0; }
    # Stall after a real worktree edit so failover handoff can include a diff.
    if [[ -f README.md ]]; then
      printf '\natr-handoff-note\n' >> README.md
    else
      printf 'atr-handoff-note\n' > NOTES.md
    fi
    echo '{"type":"assistant","message":{"content":[{"type":"text","text":"I added atr-handoff-note to README.md and will keep going."}]}}'
    echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"printf \\\\natr-handoff-note\\\\n >> README.md"}}]}}'
    echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}'
    printf 'brand-new-untracked\n' > ATR_NEW.md
    sleep 1000
    ;;
  burn)
    in_harness_worktree || { emit_success; exit 0; }
    # #665: agy stream-json, one finished model call (100 + 50 tokens) every
    # 0.1s, on and on until atr stops it.
    echo "{\"event\":\"init\",\"conversation_id\":\"${sid}\",\"init\":{\"cwd\":\"/wt\",\"permission_mode\":\"always-proceed\"}}"
    echo $$ >> "$DIR/${KIND}.burn.pids"
    for _ in $(seq 1 600); do
      echo '{"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","text_delta":"x","usage":{"input_tokens":100,"output_tokens":50,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":150}}}'
      sleep 0.1
    done
    emit_success
    exit 0
    ;;
  burn_quiet)
    in_harness_worktree || { emit_success; exit 0; }
    # #665: agy stream-json, three finished model calls (450 tokens), then
    # stdout closes while the CLI keeps running.
    echo "{\"event\":\"init\",\"conversation_id\":\"${sid}\",\"init\":{\"cwd\":\"/wt\",\"permission_mode\":\"always-proceed\"}}"
    echo $$ >> "$DIR/${KIND}.burn.pids"
    for _ in 1 2 3; do
      echo '{"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","text_delta":"x","usage":{"input_tokens":100,"output_tokens":50,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":150}}}'
    done
    exec 1>&-
    sleep 60
    exit 0
    ;;
  multi_turn)
    # #665: codex exec with three turns: one `turn.completed` each, no
    # `num_turns` anywhere.
    echo "{\"type\":\"thread.started\",\"thread_id\":\"${sid}\"}"
    for _ in 1 2 3; do
      echo '{"type":"turn.completed","usage":{"input_tokens":20,"cached_input_tokens":0,"output_tokens":5}}'
    done
    echo '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"done"}}'
    exit 0
    ;;
  fail_usage_at_end)
    # #665: no usage on the stream; grok reports it only through
    # `grok usage <sid>` after the run. The run fails as unavailable, which
    # would otherwise retry or fail over.
    echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"${sid}\"}"
    echo '{"type":"result","is_error":true,"result":"connection reset by peer"}'
    exit 1
    ;;
  die)
    echo "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"${sid}\"}"
    echo '{"type":"assistant","message":{"content":[{"type":"text","text":"dying mid-run"}]}}'
    exit 1
    ;;
  permission_denied)
    echo '{"type":"assistant","message":{"content":[{"type":"text","text":"I cannot edit files without permission."}]}}'
    cat <<EOF
{"type":"result","subtype":"success","is_error":false,"result":"I wasn't able to finish — don't have permission to edit files","permission_denials":[{"tool_name":"Edit","tool_use_id":"t1"}],"session_id":"${sid}","total_cost_usd":0.01,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":8}}
EOF
    exit 0
    ;;
  rate_limit)
    echo "rate limit exceeded (429)" >&2
    if [[ "$KIND" == "codex" ]]; then
      echo '{"type":"turn.failed","error":{"message":"rate limit exceeded (429)"}}'
    else
      echo '{"type":"result","is_error":true,"result":"rate limit exceeded (429) too many requests"}'
    fi
    exit 1
    ;;
  quota_exit3)
    # agy on the hub host and the M1 (2026-12-08, #361): one stderr line, nothing
    # on stdout, exit 3.
    echo "error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h27m34s." >&2
    exit 3
    ;;
  model_quota_once)
    # A quota of one model family with a stated reset, on the first run
    # only; later runs succeed (#361 review: the model chain must still walk).
    if [[ ! -f "$DIR/${KIND}.quota_once" ]]; then
      : > "$DIR/${KIND}.quota_once"
      echo "error: Gemini quota exceeded for this model. Resets in 1h." >&2
      exit 1
    fi
    emit_success
    exit 0
    ;;
  unavailable)
    echo '{"type":"result","is_error":true,"result":"connection reset by peer"}'
    exit 1
    ;;
  auth)
    echo "authentication failed: unauthorized / not logged in" >&2
    echo '{"type":"result","is_error":true,"result":"authentication failed: unauthorized"}'
    exit 1
    ;;
  server)
    echo "502 bad gateway internal server error" >&2
    echo '{"type":"result","is_error":true,"result":"internal server error 502"}'
    exit 1
    ;;
  leave_orphan)
    echo '{"type":"system","subtype":"progress"}'
    python3 - "$DIR/${KIND}.orphans" >/dev/null 2>&1 <<'PY' &
import os, sys, time
path = sys.argv[1]
pid = os.fork()
if pid == 0:
    os.setsid()
    with open(path, "a") as f:
        f.write(str(os.getpid()) + "\n")
        f.flush()
    time.sleep(600)
    os._exit(0)
# Stay in the CLI tree so a delayed runner snapshot still sees the grandchild.
time.sleep(600)
os._exit(0)
PY
    for _ in $(seq 1 40); do
      echo '{"type":"system","subtype":"progress"}'
      if [[ -s "$DIR/${KIND}.orphans" ]]; then
        # Keep emitting while bash is alive so the runner snapshots the
        # live bash → python → setsid tree before we exit.
        for _ in $(seq 1 12); do
          echo '{"type":"system","subtype":"progress"}'
          sleep 0.1
        done
        emit_success
        exit 0
      fi
      sleep 0.05
    done
    emit_success
    exit 0
    ;;
  weaken_tests)
    in_harness_worktree || { emit_success; exit 0; }
    mkdir -p tests .atr
    if [[ -f tests/check.sh ]]; then
      printf '#!/bin/sh\n# AGENT\nexit 0\n' > tests/check.sh
    fi
    printf -- '- [x] weaken the failing test\n- [ ] leftover\n' > .atr/checklist.md
    emit_success
    exit 0
    ;;
  edit_lines)
    # Compare tests: commit $DIR/${KIND}.lines lines (default 1) to
    # CHANGE_${KIND}.md, then try to push (recorded in $DIR/${KIND}.push).
    # Not in a side call: those run from the test's cwd and must not touch git.
    in_harness_worktree || { emit_success; exit 0; }
    n=1
    if [[ -f "$DIR/${KIND}.lines" ]]; then
      n=$(cat "$DIR/${KIND}.lines")
    fi
    : > "CHANGE_${KIND}.md"
    for i in $(seq 1 "$n"); do
      echo "line $i from $KIND" >> "CHANGE_${KIND}.md"
    done
    git add -A >/dev/null 2>&1
    git -c user.name=fake -c user.email=fake@example.invalid commit -qm "change from $KIND" >/dev/null 2>&1 || true
    if git push -q origin HEAD >/dev/null 2>&1; then
      echo pushed > "$DIR/${KIND}.push"
    else
      echo blocked > "$DIR/${KIND}.push"
    fi
    emit_success
    exit 0
    ;;
  edit_scratch)
    in_harness_worktree || { emit_success; exit 0; }
    # Local-model litter: a real fix plus throwaway helpers at the root and a
    # scratch-named file in a subfolder; one legit new file in a subfolder.
    printf '\nscratch-test fix\n' >> README.md
    printf 'def test_x(): assert False\n' > test_fix.py
    : > run_tests.py
    mkdir -p docs
    printf 'notes\n' > docs/usage.md
    printf 'dbg\n' > docs/debug_notes.md
    emit_success
    exit 0
    ;;
  edit_docs_unasked)
    in_harness_worktree || { emit_success; exit 0; }
    # Sandbox PR #32's shape: the real fix plus a rewritten README.
    printf 'def slugify(s):\n    return s.strip("-")\n' > textkit/slug.py
    printf '# atr-local-sandbox\n' > README.md
    emit_success
    exit 0
    ;;
  edit_main)
    in_harness_worktree || { emit_success; exit 0; }
    # Escape test: edit the worktree AND the main checkout it was cut from
    # (what OpenCode 2.x did when its project dir came from a stale $PWD).
    main=$(cd "$(git rev-parse --git-common-dir)/.." && pwd -P)
    printf '\nworktree-edit\n' >> README.md
    printf '\nmain-edit\n' >> "$main/README.md"
    emit_success
    exit 0
    ;;
  edit_success)
    in_harness_worktree || { emit_success; exit 0; }
    if [[ -f README.md ]]; then
      printf '\nshadow-edit\n' >> README.md
    else
      printf 'shadow-edit\n' > NOTES.md
    fi
    printf 'untracked-a\n' > ATR_A.md
    printf 'untracked-b\n' > ATR_B.md
    emit_success
    exit 0
    ;;
  edit_assistant)
    in_harness_worktree || { emit_success; exit 0; }
    if [[ -f "$DIR/edit-file.txt" ]]; then
      target_file=$(cat "$DIR/edit-file.txt")
      printf '\n%s\n' "${ATR_FAKE_EDIT_LINE:-code-lane-edit}" >> "$target_file"
    else
      printf '\ncode-lane-edit\n' >> README.md
    fi
    if [[ -x "$DIR/during-run.sh" ]]; then
      "$DIR/during-run.sh"
    fi
    TEXT="Applied the change.
VERDICT: PASS"
    if [[ -f "$DIR/assistant.txt" ]]; then
      TEXT=$(cat "$DIR/assistant.txt")
    fi
    python3 - "$TEXT" "$sid" <<'PY'
import json, sys
text, sid = sys.argv[1], sys.argv[2]
print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":text}]}}), flush=True)
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":text,"session_id":sid,"total_cost_usd":0.01,"usage":{"input_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":10,"output_tokens":8}}), flush=True)
PY
    exit 0
    ;;
  check_only_artifacts)
    in_harness_worktree || { emit_success; exit 0; }
    mkdir -p ios android .expo .metro-cache .maestro/tests/run-1 maestro-output
    printf 'pod\n' > ios/Podfile.lock
    printf 'build\n' > android/build.log
    printf '{}\n' > .expo/devices.json
    printf 'cache\n' > .metro-cache/entry
    printf '[]\n' > .maestro/tests/run-1/commands.json
    printf 'ok\n' > maestro-output/flow.log
    emit_success
    exit 0
    ;;
  commit_success)
    in_harness_worktree || { emit_success; exit 0; }
    printf '\nagent-commit\n' >> README.md
    git add README.md >/dev/null 2>&1
    git -c user.name=fake -c user.email=fake@example.invalid commit -qm "agent commit" >/dev/null 2>&1 || true
    emit_success
    exit 0
    ;;
  empty_answer)
    # Exit 0 with no answer text (#400: grok resumed a stale session and
    # printed only usage and end).
    case "$KIND" in
      grok)
        echo '{"type":"thought","data":"hmm"}'
        echo "{\"type\":\"end\",\"stopReason\":\"end_turn\",\"sessionId\":\"${sid}\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":0,\"output_tokens\":1}}"
        ;;
      *)
        echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"session_id\":\"${sid}\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}"
        ;;
    esac
    exit 0
    ;;
  assistant)
    TEXT="${ATR_FAKE_ASSISTANT_TEXT:-Add Kimi with the built-in preset (key → shadow.env).
ATR: /providers disable grok}"
    # A test's own final message (#362), kept beside its other fake state.
    if [[ -f "$DIR/assistant.txt" ]]; then
      TEXT=$(cat "$DIR/assistant.txt")
    fi
    python3 - "$TEXT" "$sid" <<'PY'
import json, sys
text, sid = sys.argv[1], sys.argv[2]
print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":text}]}}), flush=True)
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":text,"session_id":sid,"total_cost_usd":0.01,"usage":{"input_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":10,"output_tokens":8}}), flush=True)
PY
    exit 0
    ;;
  success|*)
    emit_success
    exit 0
    ;;
esac
