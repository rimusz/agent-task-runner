# Runbook: rehearse a pre-release atr with a full hub and workers on real machines

Before a release is cut, or before a released version is installed on the live hosts, run the commit under test as a **temporary** hub on one machine and **temporary** workers on other machines, and walk it through eight scenarios. The rehearsal uses the real network between the machines (the tailnet) and the real atr binary. Everything else is fake: GitHub, the agent CLIs, Tincan. It needs no secret and writes nothing outside `/tmp`.

It answers one question: does the hub, with workers on several machines, still claim, place, follow, resume and stay quiet the way [HUB.md](../HUB.md) says, on this exact commit?

CI already runs the same chain on one machine (`tests/hub_first_start.rs`, `tests/hub_heartbeat.rs`, `tests/hub_routing.rs`, `tests/hub_dashboard.rs`). What CI cannot show is several real machines: reports that cross the network, a hub that goes away while workers on other hosts keep working, and a worker page that must not be readable from another machine.

Plan about two hours for three machines, most of it waiting for builds.

## Hard safety rules

Read these first. They apply to every person and every agent taking part, on every machine.

1. **Never touch the live atr.** Not its process, not its launchd services (`dev.atr.serve`, `dev.atr.hub`), not `~/.config/atr`, not `~/.local/share/atr`, not its ports. On every machine, write down the live atr's pid and start time before you begin and compare them at the end ([step 0](#step-0-every-machine-record-the-live-atr-reserve-the-ports)). The record is read-only: `launchctl list`, `ps`, `lsof`.
2. **Temp folders and a reserved port range only.** Everything lives under `/tmp/atr-reh-<name>/` with its own `HOME`, config, state db, worktrees and log. Ports are `17500` to `17519` and nothing else. If one of them is busy, stop and find out why; do not pick the next free port by guessing.
3. **Every atr command goes through the stage helpers** (`start`, `stop`, `A`). They set a temp `HOME`, an empty environment and `--config`. Never type a bare `atr …` in a rehearsal shell: that is the installed atr on the live config.
4. **Throwaway launchd labels only if you need them, and remove them.** The rehearsal below starts atr by hand and loads nothing into launchd. If you must check service loading, see [Optional: launchd](#optional-launchd-with-throwaway-labels).
5. **No real GitHub, Slack, Telegram, Tincan or agent.** No token is copied, exported or printed. If a step seems to need a secret, the step is wrong.
6. **Never push or merge from the rehearsal.** The dummy repos have no remote. Do not point a rehearsal config at a real checkout.
7. **Know who can reach a rehearsal port.** The workers below listen on every interface (`0.0.0.0`), so their `/status` is readable from the local network as well as the tailnet while the rehearsal runs. Do that only on a network you trust. On a shared network, listen on the tailnet address instead ([why](#why-it-is-built-this-way)).
8. **Clean up everything at the end** and prove it ([Clean up](#clean-up-every-machine)): no rehearsal process, no listener on the reserved ports, no `/tmp/atr-reh-*` folder, the live atr unchanged.

If any rule cannot be kept on a machine, leave that machine out.

## The setup

```mermaid
flowchart LR
  subgraph Lead["Lead machine (MacBook)"]
    Hub["temp hub :17500"]
    Shim["shim server :17501"]
    FakeGH["fake GitHub (files)"]
    Shim --> FakeGH
    Hub --> FakeGH
  end
  subgraph M1["Worker machine (M1)"]
    W1["temp worker reh-m1 :17510"]
  end
  subgraph HostA["Worker machine (host-a)"]
    W2["temp worker reh-mhost :17510"]
  end
  W1 -->|"gh shim: POST /gh"| Shim
  W2 -->|"gh shim: POST /gh"| Shim
  W1 -->|"POST /hub/report"| Hub
  W2 -->|"POST /hub/report"| Hub
  Hub -->|"GET /status"| W1
  Hub -->|"GET /status"| W2
```

| Machine | Rehearsal role | Folder | Listens on | Name in the hub |
|---|---|---|---|---|
| Lead (MacBook in the first run) | hub, and the one fake GitHub | `/tmp/atr-reh-hub` | `<lead tailnet IP>:17500` (hub), `<lead tailnet IP>:17501` (shim server) | |
| M1 | worker | `/tmp/atr-reh-m1` | `0.0.0.0:17510` | `reh-m1` |
| host-a | worker | `/tmp/atr-reh-mhost` | `0.0.0.0:17510` | `reh-mhost` |

The machine names are the fleet of the first run. Nothing in the steps depends on them: any machines on one tailnet work, and a third worker is one more row.

What is fake, and where it comes from:

| Real thing | In the rehearsal |
|---|---|
| GitHub | `tests/fixtures/fake-gh-hub.sh`, on the lead only. Issues and labels are files. Workers reach it through a small `gh` **shim** that sends its arguments to the lead (`POST http://<lead>:17501/gh`). |
| Agent CLIs | `tests/fixtures/fake-agent.sh` copied as `claude` and `grok`, behaviour `success 90`: every task "works" for 90 seconds and then succeeds. |
| Tincan (the end-wake) | `tests/fixtures/fake-tincan.sh` on the lead. It writes each call to a log; that log is how you count end-wakes. |
| Telegram, Slack | Off in every rehearsal config. The first run used a fake Telegram on the lead; nothing in the scenarios needs one. |
| Repos | Two per machine, `acme/reh-alpha` and `acme/reh-beta`: an empty commit, no remote. |
| Android tools | A no-op `adb` on each worker, so the worker reports the `android` capability and can take that proof lane. |

Each worker watches both repos with the labels `atr:<name>,atr:<name>:ios,atr:<name>:android`. The hub lists `reh-alpha` under `[hub.allowed_workers]` for `reh-m1` only; `reh-beta` may go to either worker.

### Why it is built this way

- **One shared fake GitHub.** The fake `gh` keeps issues as files on the machine it runs on. With one copy per machine, the hub's label edit on the lead never reaches the workers and no task ever starts. So there is one copy, on the lead, and the workers' `gh` is the shim.
- **The fake `gh` must answer `gh api repos/<slug>/issues/<n>`.** A proof lane asks GitHub for its issue with that call before every start. The fixture answers it with an issue object (`state` `open` or `closed`) since #268, and the shim server passes the call through like any other. A commit older than that answers `[]`: atr then logs `proof lane: could not ask GitHub about acme/reh-alpha#1, starting at the base branch: unknown issue state` and starts anyway, which hides the closed-issue check you are here to see. The first run hit exactly this; [scenario 1](#1-the-hub-starts-on-an-empty-state-db) checks for the line.
- **The hub listens on its tailnet address, not on loopback.** A live hub stays on loopback behind Tailscale Serve. The rehearsal does not change any machine's Serve config, so the hub must listen where the workers can reach it: its tailnet address (or `0.0.0.0`). On loopback, every worker report fails with `Connection refused`.
- **Workers listen on `0.0.0.0`.** The hub has to read `/status` from another machine, and the worker's own page needs a loopback side to be tested. atr logs `HTTP listen is not loopback` at start; that is expected here and nowhere else. `0.0.0.0` is every interface, the local network included: anyone there can read the rehearsal worker's `/status` (dummy task titles, no secret; the write routes still need the token in the stage folder). On a shared network set `listen = "<this machine's tailnet IPv4>:17510"` on that worker instead. It then has no loopback side, so the loopback lines of [scenario 6](#6-drain-a-worker-and-its-own-page) cannot be run on it; run those on a worker that sits on a trusted network.
- **Agents on different machines cannot message each other.** There is no cross-machine agent-to-agent channel in this setup, and a dispatch or task id from one machine's coordinator means nothing on another machine. A person or a bot relays between the machines (the lead's tailnet IP, the shim's sha256, "start now", results), or you keep plain files and a script. Decide who relays before you start.

## What you need

- The full commit sha under test, and a green `ci` run on it. `linux-cross` has a 30 minute cap; when only that job timed out, re-run that job (`gh run rerun <run id> --failed`) and wait for it. Do not rehearse a commit whose CI is red.
- On every machine: the tailnet up, a Rust toolchain (or a binary built on a machine of the same architecture), `git`, `curl`, `/usr/bin/python3`.
- Each machine's tailnet IPv4 address (`tailscale ip -4`; on macOS the CLI may be `/Applications/Tailscale.app/Contents/MacOS/Tailscale`).
- One person or bot per machine, and one of them as the lead.
- On a machine that also does live work (host-a): a 1-minute load under 6 before a build, and one heavy build at a time. See [step 1](#step-1-every-machine-build-the-commit-under-test).

The blocks work in bash and zsh. They are written for macOS, the fleet of the first run; on Linux step 0 differs, `sed -i ''` is `sed -i`, and `shasum -a 256` is `sha256sum`.

## Step 0, every machine: record the live atr, reserve the ports

Set `NAME` to `hub` on the lead, `m1` or `mhost` on a worker. This block only reads.

```sh
NAME=hub                                   # hub | m1 | mhost
R=/tmp/atr-reh-$NAME
ls -d "$R" 2>/dev/null && echo "STOP: $R exists, a rehearsal is running or was not cleaned up"
mkdir -p "$R"
# The live atr: launchd label, pid and start time. Read-only.
{ launchctl list | grep 'dev\.atr'
  for p in $(launchctl list | awk '/dev\.atr/ && $1 != "-" {print $1}'); do
    ps -o pid=,lstart=,command= -p "$p"; done; } | tee "$R/live-before.txt"
# The reserved range must be free. This must print nothing.
lsof -nP -iTCP -sTCP:LISTEN | awk '$9 ~ /:175[01][0-9]$/'
uptime                                     # note the 1-minute load
```

On Linux the first part is `systemctl --user show atr.service atr-hub.service -p MainPID -p ActiveEnterTimestamp`.

`live-before.txt` holds one line per live service (`<pid> <last exit> dev.atr.serve`) and one `ps` line per pid with its start time. A machine with no live atr has an empty file; that is fine.

## Step 1, every machine: build the commit under test

```sh
SHA=<full commit sha under test>
git clone -q <repo URL, or the path of a checkout on this machine> "$R/src"
git -C "$R/src" checkout -q "$SHA"
( cd "$R/src" && cargo build --release )
"$R/src/target/release/atr" --version      # the commit in brackets must be the first 7 characters of $SHA
```

A build from source prints the version in `Cargo.toml` (for example `atr 0.1.1 (14bd84c)`), not the number the release will get. The commit in brackets is what counts, and it must be the same on every machine.

Keep a busy machine light. On host-a, check `uptime` first: start the build only when the 1-minute load is under 6 and no other heavy build is running, and run nothing else heavy until it is done. If the machine does not calm down, build on another machine of the same architecture, copy the one binary to `$R/src/target/release/atr`, and compare `shasum -a 256` on both sides. The fixtures under `$R/src/tests/fixtures` are still needed, so keep the clone.

## Step 2, every machine: the stage folder and the helpers

Set these first, then paste the block. It creates the stage folder, the fake agents, the dummy repos, and `env.sh` with the helpers every later step uses.

| | Lead | Worker |
|---|---|---|
| `NODE` | `hub` | `w` |
| `ROLE` | `hub` | `worker` |
| `PORT` | `17500` | `17510` |
| `LEAD_IP` | this machine's tailnet IPv4 | the lead's tailnet IPv4, as relayed |
| `W` | (not set) | `reh-m1` on the M1, `reh-mhost` on host-a |

```sh
NODE=hub; ROLE=hub; PORT=17500             # worker: NODE=w; ROLE=worker; PORT=17510; W=reh-m1
LEAD_IP=<the lead's tailnet IPv4>
```

```sh
STAGE=$R/stage; FIX=$R/src/tests/fixtures
mkdir -p "$STAGE/home" "$STAGE/bin" "$STAGE/fake" "$STAGE/$NODE" "$R/dl"
cp "$FIX/fake-agent.sh" "$STAGE/bin/claude"       # fake agent CLIs: no model, no login, no network
cp "$FIX/fake-agent.sh" "$STAGE/bin/grok"
chmod +x "$STAGE/bin/claude" "$STAGE/bin/grok"
echo "success 90" > "$STAGE/fake/claude.behavior" # every dummy task "works" for 90 seconds, then succeeds
echo "success 90" > "$STAGE/fake/grok.behavior"
echo "rehearsal prompt" > "$STAGE/$NODE/prompt.md"
for repo in reh-alpha reh-beta; do                # dummy repos: one empty commit, no remote, nothing to push to
  git init -q -b main "$STAGE/$NODE/$repo"
  git -C "$STAGE/$NODE/$repo" -c user.name=rehearsal -c user.email=rehearsal@example.invalid \
      commit -q --allow-empty -m init
done
{ echo "R=$R; NODE=$NODE; ROLE=$ROLE; PORT=$PORT; LEAD_IP=$LEAD_IP"; cat <<'EOF'
# Rehearsal helpers (temp only). In every new shell: . /tmp/atr-reh-<name>/env.sh
STAGE=$R/stage; BIN=$R/src/target/release/atr; CFG=$STAGE/$NODE/config.toml; GH=$STAGE/bin/gh
SPATH="$STAGE/bin:/usr/bin:/bin:/usr/sbin:/sbin"
start() {   # start this machine's rehearsal atr. exec: the recorded pid is atr itself
  ( exec env -i HOME="$STAGE/home" PATH="$SPATH" ATR_PLAN_USAGE=off \
      "$BIN" --config "$CFG" serve --role "$ROLE" ) >> "$STAGE/$NODE/serve.log" 2>&1 &
  echo $! > "$STAGE/$NODE/pid"; }
stop() {    # stop it, and only it: the pid must be a process started on this stage config
  p=$(cat "$STAGE/$NODE/pid")
  case "$(ps -o command= -p "$p" 2>/dev/null)" in
    *"$CFG"*) kill "$p"; while kill -0 "$p" 2>/dev/null; do sleep 0.2; done; echo "stopped $NODE (pid $p)" ;;
    *) echo "pid $p is not the rehearsal atr: nothing stopped" ;;
  esac; }
A() { env -i HOME="$STAGE/home" PATH="$SPATH" ATR_PLAN_USAGE=off "$BIN" --config "$CFG" "$@"; }   # the atr CLI on the stage config
page() { curl -sS "$@" | sed -e '/<style>/,/<\/style>/d' -e 's/<[^>]*>/ /g' | grep -v '^ *$'; }  # a page as text
code() { curl -sS -m 5 -o /dev/null -w '%{http_code}\n' "$@"; }                                    # only the HTTP status
tasks() {   # worker only: every task this machine's rehearsal atr holds
  curl -s "http://127.0.0.1:$PORT/status" | /usr/bin/python3 -c '
import json,sys
ts=json.load(sys.stdin).get("tasks",[])
print(", ".join("%s[%s]" % (t["key"], t["status"]) for t in ts) or "(no tasks)")'; }
wakes() {   # lead only: end-wakes the fake tincan recorded
  [ -f "$STAGE/bin/tincan.log" ] || { echo 0; return; }
  awk '$0=="ask"{n++} END{print n+0}' "$STAGE/bin/tincan.log"; }
placement() {   # lead only: each worker's state, and every issue the hub cannot place, from the hub's live /status
  curl -s "http://${LEAD_IP}:17500/status" | /usr/bin/python3 -c '
import json,sys
hp=json.load(sys.stdin).get("hub_placement") or {}
for w in hp.get("workers",[]): print("worker", w["name"], w["state"], w.get("reason") or "")
for i in hp.get("waiting",[]): print("waiting", i.get("issue"), "-", i.get("reason"))'; }
cards() {   # lead only: the hub dashboard's answer, as text
  curl -s "http://${LEAD_IP}:17500/hub.json" | /usr/bin/python3 -c '
import json,sys
v=json.load(sys.stdin)
print(v["overall"]["headline"], "-", v["overall"]["summary"])
for p in v["overall"]["problems"]: print("  problem:", p["text"])
for w in v["workers"]: print(" ", w["name"], "|", w["word"], "|", w["note"], "| last answer", (w["heartbeat"] or {}).get("text"))
for t in v["tasks"]["waiting"]["rows"]: print("  waiting:", t.get("what"), "|", t.get("machine"), "|", t.get("reason"))'; }
EOF
} > "$R/env.sh"
. "$R/env.sh"
providers() {   # the two fake agents, as [[provider]] tables
  cat <<TOML
[[provider]]
name = "claude"
kind = "claude"
cli = "$STAGE/bin/claude"
model = "test-model"
max_parallel = 1
args = ["-p", "--output-format", "stream-json"]
resume_flag = "--resume"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
permission_mode = "bypassPermissions"
permission_mode_flag = "--permission-mode"
config_overrides = []
reported_usage = "claude_stream"
[[provider]]
name = "grok"
kind = "grok"
cli = "$STAGE/bin/grok"
model = "test-model"
max_parallel = 1
TOML
}
```

On the lead the hub's own page is read with `page "http://${LEAD_IP}:17500/"`, and the fake GitHub is driven with `"$GH" seed | close | reopen | show` (its header in `tests/fixtures/fake-gh-hub.sh` lists them). `"$GH" show` prints every issue as `acme/reh-alpha#3 [OPEN]: atr:code,atr:reh-m1`.

`stop` checks that the pid it is about to end was started on this stage config. A pid that belongs to anything else is left alone.

## Step 3, lead: the fake GitHub, the shim and the hub's config

```sh
M1_IP=<the M1's tailnet IPv4>
HOST_A_IP=<host-a's tailnet IPv4>
cp "$FIX/fake-gh-hub.sh" "$STAGE/bin/gh"         # the one fake GitHub: issues are files in $STAGE/bin/gh-state
cp "$FIX/fake-tincan.sh" "$STAGE/bin/tincan"     # records each end-wake in $STAGE/bin/tincan.log
chmod +x "$STAGE/bin/gh" "$STAGE/bin/tincan"

# The gh shim the workers will use. It holds this machine's tailnet address and nothing secret.
cat > "$R/shim" <<SHIM
#!/bin/bash
# Rehearsal only. A gh for a rehearsal worker: it sends its arguments to the
# lead's shared fake GitHub and prints the answer. No real GitHub, no token.
a=()
for x in "\$@"; do a+=(--data-urlencode "a=\$x"); done
out=\$(mktemp /tmp/reh-gh.XXXXXX); hdr=\$(mktemp /tmp/reh-gh.XXXXXX)
trap 'rm -f "\$out" "\$hdr"' EXIT
if ! curl -sS -m 10 -o "\$out" -D "\$hdr" -X POST "\${a[@]}" http://${LEAD_IP}:17501/gh; then
  echo "fake gh: the lead's fake GitHub does not answer" >&2; exit 1
fi
cat "\$out"
err=\$(awk 'tolower(\$1)=="x-err:"{sub(/^[^:]*: */,""); print}' "\$hdr" | tr -d '\r')
[ -n "\$err" ] && echo "\$err" >&2
rc=\$(awk 'tolower(\$1)=="x-rc:"{print \$2+0}' "\$hdr")
exit "\${rc:-1}"
SHIM

# The shim server: runs the fake gh with the arguments a worker sent. No shell, one fixed program.
cat > "$R/shim-server.py" <<'PY'
#!/usr/bin/env python3
# Rehearsal only. One shared fake GitHub for every machine of the rehearsal.
#   POST /gh    form fields a=<argument>, one per gh argument
#               runs the fake gh with exactly those arguments (no shell)
#               answer: body = stdout, X-Rc = exit code, X-Err = stderr (one line)
#   GET  /shim  the worker-side gh shim, as text
# usage: shim-server.py <fake gh> <shim file> <bind address> <port>
import http.server, subprocess, sys, urllib.parse

FAKE, SHIM, BIND, PORT = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])


def run(args):
    p = subprocess.run([FAKE] + args, capture_output=True, timeout=20)
    return p.returncode, p.stdout, p.stderr


class Handler(http.server.BaseHTTPRequestHandler):
    def reply(self, code, body, headers=()):
        self.send_response(code)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/shim":
            return self.reply(404, b"not found\n")
        with open(SHIM, "rb") as f:
            self.reply(200, f.read(), [("Content-Type", "text/plain")])

    def do_POST(self):
        if self.path != "/gh":
            return self.reply(404, b"not found\n")
        size = int(self.headers.get("Content-Length") or 0)
        if size > 65536:
            return self.reply(413, b"too large\n")
        form = urllib.parse.parse_qs(self.rfile.read(size).decode(), keep_blank_values=True)
        args = form.get("a", [])
        try:
            rc, out, err = run(args)
        except Exception as e:  # a stuck or missing fake gh must not hang a worker
            rc, out, err = 1, b"", str(e).encode()
        line = " ".join(err.decode(errors="replace").split())[:300]
        self.reply(200, out, [("X-Rc", str(rc)), ("X-Err", line)])

    def log_message(self, fmt, *a):
        sys.stderr.write("%s %s\n" % (self.address_string(), fmt % a))


http.server.ThreadingHTTPServer((BIND, PORT), Handler).serve_forever()
PY

( exec /usr/bin/python3 "$R/shim-server.py" "$STAGE/bin/gh" "$R/shim" "$LEAD_IP" 17501 ) >> "$R/shim.log" 2>&1 &
echo $! > "$R/shim.pid"
sleep 1; curl -s "http://${LEAD_IP}:17501/shim" | cmp - "$R/shim" && echo "shim server is up"
shasum -a 256 "$R/shim"                          # relay this sha256 and LEAD_IP to every worker
```

The shim server listens on the lead's tailnet address only. It can do one thing: run `$STAGE/bin/gh`, the fake, with the arguments it is sent. macOS may ask whether Python may accept incoming connections; allow it for the rehearsal.

The hub's config:

```sh
cat > "$CFG" <<TOML
listen = "${LEAD_IP}:17500"
state_db = "$STAGE/hub/state.db"
worktree_root = "$STAGE/hub/work"
system_prompt_file = "$STAGE/hub/prompt.md"
repo_default_branch = "main"
display_timezone = "Asia/Dubai"
[log]
path = "$STAGE/hub/atr.log"
[github]
enabled = true
cli = "$GH"
poll_interval = "5s"
[mcp]
token_file = "$STAGE/hub/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[selfcheck]
enabled = false
$(providers)
[[repo]]
name = "reh-alpha"
path = "$STAGE/hub/reh-alpha"
github = "acme/reh-alpha"
label = "atr:hub-unused"
[[repo]]
name = "reh-beta"
path = "$STAGE/hub/reh-beta"
github = "acme/reh-beta"
label = "atr:hub-unused"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
coding_class_label = "atr:code"
poll_interval = "5s"
status_poll_interval = "30s"
placement = false
[hub.router]
enabled = false
[hub.allowed_workers]
reh-alpha = ["reh-m1"]
[notify.tincan]
enabled = true
bin = "$STAGE/bin/tincan"
[[worker]]
name = "reh-m1"
status_url = "http://${M1_IP}:17510/status"
[[worker]]
name = "reh-mhost"
status_url = "http://${HOST_A_IP}:17510/status"
TOML
```

`placement = false` and the router off keep machine load and provider quota out of the result, so a busy host-a cannot make a scenario fail. `[hub.allowed_workers]` still applies. Two intake labels are set: `atr:code` (coding, one worker, the whole issue) and `atr:go` (proof, split into an iOS and an Android lane). A hub runs no task but still needs the `[[provider]]` tables to load its config.

**Do not start the hub yet.** [Scenario 1](#1-the-hub-starts-on-an-empty-state-db) needs the workers to hold finished tasks first.

## Step 4, each worker: the shim, the config, start

Fetch the shim. **Check its sha256 against the one the lead relayed, and read it, before you make it executable.** It is 15 lines; it must do nothing but `curl` the lead's port 17501.

```sh
curl -sS -o "$R/dl/shim" "http://${LEAD_IP}:17501/shim"
shasum -a 256 "$R/dl/shim"                 # must equal the lead's sha256. If not: stop.
cat "$R/dl/shim"                           # read it. Only then:
cp "$R/dl/shim" "$STAGE/bin/gh" && chmod +x "$STAGE/bin/gh"
printf '#!/bin/sh\n# rehearsal no-op adb so the worker reports the android capability\nexit 0\n' > "$STAGE/bin/adb"
chmod +x "$STAGE/bin/adb"
"$GH" issue list --repo acme/reh-alpha --label atr:none --json number; echo "rc=$?"   # prints [] and rc=0: the shim reaches the lead

cat > "$CFG" <<TOML
listen = "0.0.0.0:17510"
state_db = "$STAGE/w/state.db"
worktree_root = "$STAGE/w/work"
system_prompt_file = "$STAGE/w/prompt.md"
repo_default_branch = "main"
display_timezone = "Asia/Dubai"
[log]
path = "$STAGE/w/atr.log"
[github]
enabled = true
cli = "$GH"
poll_interval = "5s"
coding_output = "reply"
[mcp]
token_file = "$STAGE/w/http.token"
[host]
enabled = false
max_total = 3
max_coding = 3
max_testing = 1
max_research = 3
[selfheal]
enabled = false
[selfcheck]
enabled = false
$(providers)
[[repo]]
name = "reh-alpha"
path = "$STAGE/w/reh-alpha"
github = "acme/reh-alpha"
label = "atr:${W},atr:${W}:ios,atr:${W}:android"
[[repo]]
name = "reh-beta"
path = "$STAGE/w/reh-beta"
github = "acme/reh-beta"
label = "atr:${W},atr:${W}:ios,atr:${W}:android"
[hub_report]
hub_url = "http://${LEAD_IP}:17500"
worker = "$W"
heartbeat_interval = "10s"
trust_plain_http = true   # plain http over the tailnet: without it the worker ignores the hub's drain and cancels (#555)
TOML

start; sleep 5
code "http://127.0.0.1:$PORT/health"       # 200
grep -E 'WARN|ERROR' "$STAGE/w/atr.log"
```

Write `${W}` with the braces: in zsh, `$W:android` is read as `$W` with the `:a` modifier and gives a path instead of a label.

`coding_output = "reply"` means a task only answers: nothing is committed, pushed or opened. Each fake provider has `max_parallel = 1`, so a worker has one worktree slot per repo and provider ([scenario 7](#7-held-worktree-slots) uses that).

Expected warnings at this point, and no others:

```text
WARN HTTP listen is not loopback listen=0.0.0.0:17510
WARN auth probe:
- claude: logged out (no Claude credentials and CLAUDE_CODE_OAUTH_TOKEN is unset)
- grok: logged out (no grok auth file)
WARN hub report failed: keeping task events from now on (up to 100) and retrying: POST http://<lead>:17500/hub/report: … Connection refused …
```

- `auth probe`: the temp `HOME` has no agent sign-in. The fake agents need none.
- `hub report failed`: the hub is not up yet. It must appear **once**, not every 10 seconds. The worker keeps its task reports and retries by itself.

A later `ignoring unusable --model: test-model is not a full Claude model id` line is expected too. `model = "test-model"` is not a pin: for a `claude` provider atr drops a model that is not a full id and passes no `--model`. The fake agent does not care.

## The scenarios

Run them in order: each one leaves the state the next one starts from. Issue numbers below are examples; use any number once. All `"$GH" seed …` lines run on the lead, because the fake GitHub is there.

For every scenario write down: the time it started in UTC with Dubai in brackets (`10:30 UTC (14:30 Dubai)`), what you saw, and pass or fail.

### 1. The hub starts on an empty state db

Expected (#234): a hub whose state db is new records what its workers already hold as history. It opens no cycle for those tasks and sends no end-wake.

Give each worker an old task first. The hub is still down.

```sh
# lead
"$GH" seed acme/reh-alpha 1 atr:reh-m1:ios "old lane on m1"
"$GH" seed acme/reh-beta 2 atr:reh-mhost "old task on mhost"
```

Each worker picks its issue up within 5 seconds and the task runs for 90 seconds. On each worker, wait until `tasks` shows it ended (`reh-alpha-1-ios[waiting]` on the M1, `reh-beta-2[waiting]` on host-a; `done` is fine too). On the M1 also check the shim's `gh api` answer:

```sh
grep -c 'proof lane: could not ask GitHub' "$STAGE/w/atr.log"     # 0
```

If that prints 1 or more, the fake `gh` on the lead does not answer `gh api repos/<slug>/issues/<n>` with an issue object: the commit under test is older than #268. Stop and take a commit that has it.

Now start the hub, for the first time. The state db file must not exist yet. `atr doctor` on the hub's config creates it (the first run found that out), and the hub would then start on a file that is already there. To rehearse a true first start, check and delete it.

```sh
# lead
ls "$STAGE"/hub/ | grep '^state\.db'      # nothing. If it lists files, an earlier command made them:
                                         # rm "$STAGE"/hub/state.db*  (the stage file only), then go on
start; sleep 20
code "http://${LEAD_IP}:17500/health"      # 200
grep -E 'hub: (started|new state db|first read of this worker|observed lane|end-wake sent)' "$STAGE/hub/atr.log"
A hub cycles --all
wakes
"$GH" show
```

Pass means:

- the log has `hub: started; no in-flight lanes in the state db`, `hub: new state db; tasks a worker already shows are recorded as history and not adopted or woken for …`, and one `hub: first read of this worker; … worker=reh-m1 tasks=1 in_flight=0` line per worker;
- there is no `hub: observed lane` and no `hub: end-wake sent` line;
- `A hub cycles --all` prints `no hub cycles recorded`, `wakes` prints `0`, and `"$GH" show` lists issues 1 and 2 with the labels you seeded, unchanged.

Start the hub only after the old tasks have ended. A task that is still running at the hub's first read is recorded too, but the hub follows it again once it ends, and the picture is harder to read.

### 2. Workers register and show heartbeats

Expected (#209, #211): each worker's pushed heartbeat reaches the hub with its age, and the one hub dashboard lists both machines.

```sh
# lead
A worker list
A status | grep '^hub heartbeats'
cards
# each worker
A status | grep '^hub report'
grep 'hub report' "$STAGE/w/atr.log" | tail -2
```

Pass means:

- `A worker list` prints `allowed: acme/reh-alpha -> reh-m1`, then both workers as `[up, running 0, …] · heartbeat <N>s ago` with N at most about 10. Run it again: the age has moved.
- `cards` prints `All good` with a summary, and one line per machine with `Up` and a `last answer` a few seconds old. A `problem:` line is a finding: write it down with its text.
- On each worker `A status` prints `hub report: as reh-m1 to http://<lead>:17500/hub/report — last ok <N>s ago`, and its log has `hub report: the hub answers again` after the one earlier warning.
- In a browser on any tailnet device, `http://<lead tailnet IP>:17500/` shows the hub dashboard with one card per machine.

Two different readings are both called a heartbeat: `atr worker list` shows the heartbeat the worker **pushes**; the card on the dashboard shows the last time the worker's `/status` **answered** the hub.

`no heartbeat yet` for a worker that is `up`: its reports do not arrive. Check `hub_url` on that worker, and that the hub listens on its tailnet address and not on loopback.

### 3. Lane placement

Expected (#216): an issue of a repo that is allowed on one worker only goes there and nowhere else. When that worker cannot take it, the hub waits and says why in plain words.

```sh
# lead: reh-alpha is allowed on reh-m1 only
"$GH" seed acme/reh-alpha 3 atr:code "placement: alpha stays on m1"
sleep 20; "$GH" show; A hub cycles
```

Pass: issue 3 reads `atr:code,atr:reh-m1`, `A hub cycles` shows `acme/reh-alpha#3 [open]` with a lane on `reh-m1` and the task key `reh-alpha-3`, and `tasks` on host-a never shows `reh-alpha-3`. Let it finish (about 90 seconds): the cycle is `[passed]` in `A hub cycles --all`, `wakes` goes up by one and the issue reads `atr:reh-m1`.

Then turn GitHub intake off on the allowed worker:

```sh
# M1
stop
sed -i '' '/^\[github\]/,/^\[mcp\]/ s/^enabled = true/enabled = false/' "$CFG"
start; sleep 10
# lead
"$GH" seed acme/reh-alpha 4 atr:code "placement: nobody can take it"
sleep 20; "$GH" show
A status | grep '^hub '
placement
grep 'hub: waiting' "$STAGE/hub/atr.log" | tail -1
cards
```

Pass:

- issue 4 still reads `atr:code` only: nothing was claimed, and it did not spill over to host-a;
- `A status` on the lead prints a `hub workers: …` line and `hub waiting: acme/reh-alpha#4 — no worker can take it (reh-m1: GitHub intake off; not allowed for acme/reh-alpha coding: reh-mhost)`. It starts `no worker can take it`, not `no worker under limits`, because waiting will not end it; the worker that may take the issue is named with its own reason, and the one the list keeps off the repo closes the line;
- `placement` (the hub's live `/status`) prints `worker reh-m1 blocked GitHub intake off` and the same reason, and the hub's log has it in one `hub: waiting` line, written when the wait started, not once per poll;
- `cards` prints `Needs attention`, a `problem:` line for the issue no machine can take, and the M1 as `Limited` with `GitHub intake is off on this machine, so the hub cannot hand it work`;
- on the M1, `A status` prints `github intake: off  ([github] enabled = false)` and its log has `github poller not started: [github] enabled = false`.

`A status` reads the hub lines from the running hub. With the hub stopped it prints `hub workers: unknown (atr serve does not answer on <listen>: …)` instead, which is right, not a finding. A `SIGHUP` to the stage worker applies the intake change as well (its log then says `github poller stopped: …`); the stop and start here is only the simpler thing to check.

Turn it back on:

```sh
# M1
stop
sed -i '' '/^\[github\]/,/^\[mcp\]/ s/^enabled = false/enabled = true/' "$CFG"
start
```

Issue 4 is claimed on the hub's next poll and goes to `reh-m1`. Let it finish.

Last, a proof issue on the repo that both workers may take:

```sh
# lead
"$GH" seed acme/reh-beta 5 atr:go "placement: one lane per machine"
sleep 20; "$GH" show; A hub cycles
```

Pass: issue 5 lost `atr:go` and carries one `:ios` and one `:android` lane label, on two different workers (which platform lands where is not fixed). Each worker's `tasks` shows its lane (`reh-beta-5-ios` or `reh-beta-5-android`). When both lanes have passed, `wakes` goes up by one, not two.

If both lanes wait, run `A status | grep '^hub '` on the lead: a worker without the `ios` capability (`xcrun simctl help` fails there) or without the no-op `adb` cannot take that lane.

Two proof lanes on one worker run one after the other here (`max_testing = 1`). The second one says why it waits: `waiting for a testing slot: 1 of 1 in use by <the first lane's task>` in `A status` and once in the log.

### 4. Merged and closed issues are left alone

Expected (#233): the hub does not claim, adopt or wake for an issue or pull request that GitHub has merged or closed.

Wait until the lanes of scenario 3 have ended, so both workers are idle.

```sh
# lead
W0=$(wakes)
"$GH" seed acme/reh-beta 6 atr:code "closed before the hub saw it" closed
sleep 20; "$GH" show | grep '#6'             # [CLOSED]: atr:code, untouched

# Two lanes the hub did not claim. The hub is down while they start, so it meets
# both tasks only after GitHub already has its answer for #8.
stop
"$GH" seed acme/reh-beta 7 atr:reh-mhost:ios "open lane the hub did not claim"
"$GH" seed acme/reh-beta 8 atr:reh-m1:android "lane of a pull request that is merged"
sleep 15                                     # both workers have started their task
"$GH" close acme/reh-beta 8 merged
start; sleep 20
grep 'hub: observed lane' "$STAGE/hub/atr.log"
A hub cycles

# An open cycle whose issue is merged while its task runs.
"$GH" seed acme/reh-beta 9 atr:code "merged while its cycle is open"
sleep 20; A hub cycles                       # #9 [open], on one worker
"$GH" close acme/reh-beta 9 merged
sleep 45
grep 'hub: issue no longer open' "$STAGE/hub/atr.log" | tail -2
"$GH" show; A hub cycles; wakes; echo "before: $W0"

# Close the control too, so no cycle is left open for the next scenario.
"$GH" close acme/reh-beta 7
sleep 45; A hub cycles                       # no open hub cycles
```

Pass:

- **#6** (closed, with an intake label): still `atr:code`, no cycle, no task on any worker.
- **#7** (open, the control): the log has one `hub: observed lane` line with `issue=7`, and `A hub cycles` lists it. It shows that the hub does adopt a lane it did not claim.
- **#8** (merged before the hub saw its task): no `hub: observed lane` line with `issue=8` and no cycle, although its task is on the M1.
- **#9** (merged with an open cycle): the log has `hub: issue no longer open on GitHub; cycle dropped, no wake`; `A hub cycles` no longer lists it; its labels are unchanged; the dashboard's **Behind the scenes** list says `no longer open on GitHub; the hub dropped it and woke nobody (merged)`.
- **#7 again**, once closed: its cycle is dropped the same way, and the last `A hub cycles` prints `no open hub cycles`.
- `wakes` equals `$W0` throughout: nobody was woken for 6, 7, 8 or 9. (One observed proof lane that passes does not wake by itself: a pass wake waits for both lanes.)

The tasks of 7, 8 and 9 stay on their worker and finish there. That is intended: the hub ignores them, it does not cancel them.

### 5. Kill the hub in the middle of a task

Expected (#211): a restarted hub goes on following the lanes that were in flight, on the same worker with the same task. Nothing is claimed twice and the end-wake goes out once.

```sh
# lead
W0=$(wakes)
"$GH" seed acme/reh-beta 10 atr:code "hub dies mid-task"
sleep 20; A hub cycles                       # #10 [open], a lane with its task key
stop                                         # the hub is gone; the task keeps running on its worker
sleep 100                                    # the task ends while the hub is down
wakes                                        # still $W0: no hub, no wake
start; sleep 20
grep 'resuming in-flight lanes' "$STAGE/hub/atr.log" | tail -1
A hub cycles --all | grep '#10'
wakes; "$GH" show | grep '#10'
```

Pass: the log line reads `hub: started; resuming in-flight lanes from the state db: acme/reh-beta#10 task on <worker>`; the cycle is `[passed]`; `wakes` is `$W0 + 1`, exactly one; issue 10 carries the worker label and no `atr:code` (the class label was removed at the end of the one cycle, so it was not claimed a second time). On that worker, `A status | grep '^hub report'` is back to `last ok`.

Repeat it with the hub back **before** the task ends (`stop; sleep 5; start` about 20 seconds after the seed): the same lane is still `assigned` to the same worker with the same task key after the restart, and the cycle passes when the task ends.

### 6. Drain a worker, and its own page

Expected (#242): a drained worker says `Draining` on its own small page. That page answers on the machine itself only: not on its tailnet address, and `/machine` is 404.

```sh
# lead
A worker drain --name reh-mhost
# host-a, after one heartbeat (10 seconds)
MY_IP=<this machine's tailnet IPv4>
page "http://127.0.0.1:$PORT/" | sed -n 1,6p
code "http://127.0.0.1:$PORT/"               # 200
code "http://${MY_IP}:$PORT/"                # 404: the page is not on the tailnet address
code -H "Host: 127.0.0.1:$PORT" "http://${MY_IP}:$PORT/"    # 404: a loopback Host from another address is not local
code -H 'X-Forwarded-For: 100.64.0.9' "http://127.0.0.1:$PORT/"   # 404: what a proxy such as Tailscale Serve sends
code "http://127.0.0.1:$PORT/machine"        # 404
code "http://${MY_IP}:$PORT/machine"         # 404
code "http://${MY_IP}:$PORT/status"          # 200: what the hub reads still answers
# lead, the same from another machine
code "http://${HOST_A_IP}:17510/"              # 404
code "http://${HOST_A_IP}:17510/status"        # 200
A worker list                                # reh-mhost … [draining]
"$GH" seed acme/reh-beta 11 atr:code "goes to the worker that is not drained"
sleep 20; "$GH" show | grep '#11'            # atr:code,atr:reh-m1
A worker undrain --name reh-mhost
```

Pass: the page's first lines read `reh-mhost`, `Draining`, `finishing its work; the hub gives it nothing new`; every `code` line prints the number in its comment; issue 11 went to `reh-m1`; after `undrain` and one heartbeat the page says `Up` again.

The page has no task names, no raw states and no JSON. Times on it read `10:30 UTC (14:30 Dubai)`.

### 7. Held worktree slots

Expected (#212): a finished task whose worktree still has undelivered work keeps its slot. The next task says so, in words, and runs on the next provider instead of waiting for nothing.

Each provider has one slot per repo here (`max_parallel = 1`). The fake agents edit nothing, so make the leftover work by hand. Use the worker that ran issue 3 or 4 (the M1) and repo `reh-alpha`.

```sh
# M1
tasks                                        # reh-alpha-4[waiting]: parked after its run
SLOT="$STAGE/w/work/reh-alpha/.atr/wt/claude-0"
git -C "$SLOT" status -sb | head -1          # ## atr/reh-alpha-4: the tree is still that task's
echo "leftover" > "$SLOT/leftover.txt"       # undelivered work in the claude slot
A slots                                      # claude-0 … held by reh-alpha-4 (idle, 1 uncommitted file)
# lead
"$GH" seed acme/reh-alpha 12 atr:code "falls back to the next provider"
# M1, about 20 seconds later
grep 'starting CLI' "$STAGE/w/atr.log" | grep 'task=reh-alpha-12' | cut -c1-140    # provider=grok: the claude slot is held, so it runs on grok
```

While `reh-alpha-12` runs on grok (90 seconds), the claude slot is held and the grok slot is in use. Seed one more right away:

```sh
# lead
"$GH" seed acme/reh-alpha 13 atr:code "waits for a slot"
# M1, about 20 seconds later
A status --waiting                           # reh-alpha-13 … waiting for a worktree slot: held by reh-alpha-4 (idle, 1 uncommitted file)
A slots release reh-alpha-4                  # released claude-0 (was held by reh-alpha-4)
sleep 10; A status --running                 # reh-alpha-13 is running
git -C "$SLOT" for-each-ref refs/atr/leftover                     # the saved work: refs/atr/leftover/claude-0-<unix time>
tasks                                        # reh-alpha-4 is still [waiting]
```

Pass: `A slots` names the holder and what it holds; `reh-alpha-12` ran on `grok` (the fallback); `reh-alpha-13` stayed `queued` with the `waiting for a worktree slot: held by …` reason, not a bare `queued`; after `A slots release` it started on `claude`, `reh-alpha-4` kept its status, and the leftover work is under `refs/atr/leftover/`.

If `tasks` shows the first task as `done` and not `waiting`, it does not hold a slot: use a task that is parked.

### 8. The hub is down, the workers carry on

Expected: a worker does not depend on the hub to work. It logs one warning, keeps its reports and delivers them when the hub is back.

```sh
# lead
"$GH" seed acme/reh-beta 14 atr:code "runs while the hub is down"
sleep 20; A hub cycles                       # #14 [open], note the worker
stop
# that worker
sleep 30
A status | grep '^hub report'                # … FAILING (… Connection refused …)
page "http://127.0.0.1:$PORT/" | grep -e 'Last heartbeat' -e 'Why the last'
grep -c 'hub report failed' "$STAGE/w/atr.log"
tasks                                        # reh-beta-14 is still running, then ends
# lead: hand that worker a second task directly, the hub is still down
"$GH" seed acme/reh-beta 15 atr:<that worker> "started with no hub at all"
# that worker, 100 seconds later
tasks                                        # reh-beta-14 and reh-beta-15 both ended
# lead
start; sleep 20
A worker list; A hub cycles --all | grep '#14'; wakes
```

Pass:

- with the hub down the worker's page says `the hub is not answering; it last answered <N> s ago, at HH:MM UTC (HH:MM Dubai)` with the reason below it, and the worker still shows `Up`;
- the count of `hub report failed` lines went up by **one** for this outage, not by one every 10 seconds (`hub report failed: keeping task events from now on …`; the retries that fail are at DEBUG);
- both tasks ran to the end without a hub;
- after the hub is back, the worker's log has `hub report: the hub answers again, sent <N> kept event(s)` with N at least 1, `A worker list` shows a fresh heartbeat and `last report finish …`, the cycle of #14 is `[passed]` and `wakes` went up by one.

Issue 15 was never the hub's, and it is not a proof lane, so the hub opens no cycle for it. What matters is that the worker ran it with no hub at all.

## Clean up (every machine)

Lead last: the workers' `gh` needs the shim server until they have stopped.

```sh
# each worker, then the lead
. /tmp/atr-reh-$NAME/env.sh
stop
# lead only: the shim server. Only the pid this rehearsal recorded.
case "$(ps -o command= -p "$(cat "$R/shim.pid")" 2>/dev/null)" in *"$R/shim-server.py"*) kill "$(cat "$R/shim.pid")" ;; esac

# every machine: prove it
lsof -nP -iTCP -sTCP:LISTEN | awk '$9 ~ /:175[01][0-9]$/'      # nothing
ps ax -o pid=,command= | grep "$R/" | grep -v grep              # nothing
{ launchctl list | grep 'dev\.atr'
  for p in $(launchctl list | awk '/dev\.atr/ && $1 != "-" {print $1}'); do
    ps -o pid=,lstart=,command= -p "$p"; done; } | diff - "$R/live-before.txt" && echo "live atr untouched"
ls /tmp | grep '^reh-gh\.'                                      # nothing: the shim's temp files
cat "$R/live-before.txt"                                        # paste this and the lines above into the report
rm -rf "$R"
ls /tmp | grep '^atr-reh-'                                      # nothing
```

`live atr untouched` is printed only when the label, pid and start time of every live service are the same as in step 0. If the `diff` shows a different pid or start time, the live atr restarted during the rehearsal: find out why before anything is released, and say so in the report even when the cause was unrelated.

If the lead cannot reach a worker any more, that worker's operator still runs its own clean-up. A rehearsal is not finished until every machine has reported the three "nothing" lines and `live atr untouched`.

## Optional: launchd with throwaway labels

The scenarios do not load anything into launchd. If a change to service install, restart or the split needs a real load, do it on one machine, with a temp `HOME` **and** a config path that is not `~/.config/atr/config.toml`:

- with such a config atr names its LaunchAgents `dev.atr.serve.<8 hex>` and `dev.atr.hub.<8 hex>`;
- with a `HOME` that is not the user's real home, atr refuses to load, stop or restart the live names (`dev.atr.serve`, `dev.atr.hub`, `atr.service`, `atr-hub.service`) at all.

Use ports from the reserved range, note the labels it prints, and end with `atr service uninstall` on that same config. Afterwards `launchctl list | grep 'dev\.atr'` must show the live services only, with the pids of step 0. What `atr service install` does on a real host is in [HUB-MIGRATION.md](HUB-MIGRATION.md).

## GO / NO-GO

GO needs every line. One open line is NO-GO.

- [ ] The same commit was built and run on every machine (`atr --version` shows it), and its CI is green.
- [ ] Scenario 1: empty state db, no replay, no end-wake.
- [ ] Scenario 2: both workers registered, heartbeats with an age, both on the hub dashboard.
- [ ] Scenario 3: the restricted repo stayed on its worker; with intake off the hub waited and gave the plain reason; the proof issue split across two machines.
- [ ] Scenario 4: nothing claimed, adopted or woken for a merged or closed issue.
- [ ] Scenario 5: the hub was killed mid-task, resumed the lane, and sent exactly one end-wake.
- [ ] Scenario 6: `Draining` on the worker's loopback page; the page is 404 on the tailnet address; `/machine` is 404.
- [ ] Scenario 7: `waiting for a worktree slot` shown, fallback to the next provider, release worked.
- [ ] Scenario 8: workers ran with the hub down, one warning, reports delivered when it came back.
- [ ] Only the expected warnings in every log (`grep -E 'WARN|ERROR'`), and no panic.
- [ ] Live atr untouched on **every** machine: same pid and start time as in step 0.
- [ ] Clean-up verified on **every** machine: no rehearsal process, no listener on 17500 to 17519, no `/tmp/atr-reh-*`.

A scenario that failed because of the rehearsal's own setup (a shim, a port, a typo) is not a pass: fix the setup and run that scenario again.

## What this rehearsal does not cover

A GO here means the hub and worker logic work across machines on this commit. It says nothing about:

- **Real launchd services on the live hosts.** `atr service install`, `atr upgrade`, `atr service restart` and the idle gate on host-a's real `dev.atr.hub` and `dev.atr.serve`. That is the [migration runbook](HUB-MIGRATION.md) and the [upgrade order](../hub-and-workers.md#upgrade-order), on the live hosts, after the release.
- **The real state dbs.** Schema migration of a live `state.db` and `hub-state.db` that hold months of tasks. A stage db is new, so it never migrates. A version with #246 moves a live db to schema 10 (`tasks.finished_at`) at its first start. From #283 on, the atr that migrates a db copies it first to `<db>.schema-<n>.bak` beside it, and `atr upgrade` saves both dbs of the host; after the release, check that both copies exist on the hub's host before you call the upgrade done (`state.db.schema-8.bak` and `hub-state.db.schema-8.bak` after 0.1.75, whose schema is 8) ([upgrade order](../hub-and-workers.md#upgrade-order)).
- **Real GitHub.** Tokens, rate limits, real label edits, pull requests (the fake has issues only, so a proof lane never runs at a pull request head), comments, slow or failing `gh`.
- **Real Telegram, Slack and Tincan.** Delivery, formatting, Confirm buttons, the real `tincan` binary and relay.
- **Real agents.** Sign-in, quota, plan usage meters, stalls, real edits, verify, commits and pushes. The fake agents always succeed after 90 seconds and edit nothing.
- **Tailscale Serve.** The live path is HTTPS through Serve to a loopback listener, with the `Host` check and proxy headers. The rehearsal talks plain HTTP to a tailnet address.
- **Load and placement.** `placement` and the router are off, so compute-aware placement and quota routing are not exercised.
- **Shared config** (`[shared_config]`), compare mode, lessons, the TUI and everything else outside hub and worker.

Cover those with the staging steps in the pull request that changed them, and with the first live host after the release.

## What to write down

One block per scenario, in the report and in the pull request or issue it belongs to. Plain text, no screenshots, no secrets. The form, with made-up values:

```text
Scenario 5, hub killed mid-task. Lead: MacBook. Started 10:41 UTC (14:41 Dubai).
Expected: the lane resumes on the same worker, one end-wake.
Seen (lead):   hub: started; resuming in-flight lanes from the state db: acme/reh-beta#10 task on reh-mhost
Seen (lead):   acme/reh-beta#10 [passed]      wakes: 3 -> 4
Seen (reh-mhost): hub report: the hub answers again
Result: PASS
```

- Every line that is evidence is copied as it was printed, with the machine it came from.
- Every time is UTC with Dubai in brackets.
- A result is `PASS` or `FAIL`. "Mostly" is `FAIL` with a note.
- Something that surprised you but did not fail the scenario is a **rough edge**: open an issue for it that says where it was found (machine, date), what was seen (the lines), what is wanted, and that it needs a test. Then list it under [Known rough edges](#known-rough-edges).
- End with the GO / NO-GO list and, per machine, the `live atr untouched` line and the three "nothing" lines of the clean-up.

## The first run

2026-12-04, commit `14bd84c` (`main` after #244). Hub on the MacBook, workers on the M1 (`reh-m1`) and host-a (`reh-mhost`). The first worker came up at 10:27 UTC (14:27 Dubai).

**Result: 8 of 8 scenarios passed.**

| Scenario | Result |
|---|---|
| 1. Hub start on an empty state db | PASS |
| 2. Workers register, heartbeats | PASS |
| 3. Lane placement by repo | PASS |
| 4. Merged and closed issues | PASS |
| 5. Hub killed mid-task, resumed | PASS |
| 6. Drain, and the loopback-only page | PASS |
| 7. Held worktree slots, with release | PASS |
| 8. Hub down, workers carry on | PASS |

The run also turned up eleven rough edges, none of which failed a scenario: #245 to #249 and #251 to #256, listed below.

The steps in this runbook were tightened after that run, from its lessons, and then brought in line with the fixes below. A few commands are not the ones typed that day (issue numbers, the hub being stopped for a moment in scenario 4, the `placement` helper), and several expected lines are the fixed ones, which that run did not see. So the first rehearsal that follows this text to the letter should add its own line here.

### Known rough edges

What the first run found, and what became of it. All eleven are fixed on `main`. The steps above expect the fixed behaviour, so a commit that has these changes must show it; seeing the old behaviour again is a finding.

| Issue | What the first run saw | Now |
|---|---|---|
| #245 | `atr status` on a worker said `intake=on` while `[github] enabled = false`, and the log said nothing about the GitHub poller. | Fixed (#266): `github intake: off  (…)` in `atr status`, `github poller started / stopped / not started: …` in the log. |
| #246 | Finished tasks showed the current minute as their finish time in `atr status`, and `updated` in `/status` moved on every GitHub poll. | Fixed (#269): a task has its own `finished_at`, set once when it comes to rest, and a poll no longer rewrites `updated`. State db schema 10. |
| #247 | `atr status` printed `running: (none)` in its header while it listed a running task below. | Fixed (#261): the header, the running section and `/status` use one list. |
| #248 | `hub report failed (kept 0 task event(s), retrying)`: a count that was stale at once. | Fixed (#260): the warning has no count, and `the hub answers again, sent <N> kept event(s)` has it. |
| #249 | A task waiting for a testing slot (`max_testing = 1`) was a bare `queued`. | Fixed (#274): `waiting for a testing slot: 1 of 1 in use by <task>`. |
| #251 | `starting CLI provider=…` log lines had no task key. | Fixed (#264): `task=` and `slot=` on the line. |
| #252 | `atr status` on a hub printed no `hub workers:` / `hub waiting:` lines. | Fixed (#272): the command reads them from the running hub; with the hub stopped it says `hub workers: unknown (…)`. |
| #253 | The waiting reason named a worker's passing state (`draining`, `GitHub intake off`) even for a repo that worker is never allowed to take. | Fixed (#267): workers a list keeps off the repo close the line as `not allowed for … : <names>`. |
| #254 | The dashboard headline stayed `All good` with a `Limited` machine and issues no machine could take. | Fixed (#270): `Needs attention`, and such a wait starts `no worker can take it (…)`. |
| #255 | The hub's log was mostly `hub: waiting` and `hub: cycle still open; not claiming again`, one INFO line per poll. | Fixed (#262): once when a wait starts or its reason changes, then a reminder every 10 minutes. |
| #256 | Fixtures: `fake-gh-hub.sh` answered `[]` to `gh api repos/<slug>/issues/<n>`; the fake grok slept again on `grok usage`, so its tasks took twice as long; `fake-tincan.sh` left its `---` lines out under macOS `/bin/sh`. | Fixed (#268). |

## Lessons from the first run

These are the things that cost time in the first run, each already built into the steps above.

| What happened | What to do |
|---|---|
| With a fake `gh` on every machine, the hub's label edits never reached the workers. | One fake GitHub on the lead; workers use the shim. |
| Workers logged `proof lane: could not ask GitHub about acme/reh-alpha#1, starting at the base branch: unknown issue state` and started anyway. | The fake `gh` must answer `gh api repos/<slug>/issues/<n>` with an issue object; it does since #268. Check for the line after the first proof lane ([scenario 1](#1-the-hub-starts-on-an-empty-state-db)). |
| Worker reports failed with `Connection refused` while the hub was up. | The hub must listen on its tailnet address or `0.0.0.0`, not on loopback. |
| With the hub down a worker logged one `hub report failed …` warning, kept its events and delivered them later by itself. | Expected. Count the lines; more than one per outage is a finding. |
| `auth probe: claude logged out, grok logged out` at every start. | Expected with a temp `HOME` and fake agents. |
| An agent on one machine could not message an agent on another, and a dispatch id from one machine's coordinator did not reach across machines. | Name a person or a bot who relays, or use plain files and a script. |
| `atr doctor` on the hub's config, run before the first start, created the state db. | Check that no `state.db` exists right before the first `start`; delete the stage file if it does. |
| `model = "test-model"` did not pin anything: atr dropped it for the `claude` provider (`ignoring unusable --model`). | Expected with the fake agents. Do not read a test of model pins into this rehearsal. |
| The workers listened on `0.0.0.0`, which is the local network too, not only the tailnet. | Only on a network you trust; otherwise the tailnet address. |
| `atr status` on the hub printed none of the `hub waiting:` lines the docs promised (#252). | Fixed since (#272). The `placement` helper reads the same from the hub's `/status` and stays as a second look. |
| The hub host also carries live work. | One heavy build at a time there, and only with the load under 6. |
| `ci` on the commit showed `linux-cross` failed after 30 minutes. | It is the job's time cap. Re-run that job and wait. |
| In zsh a label written as `atr:$W:android` came out as a file path. | Write `${W}`. |

When you run a rehearsal, add a dated line under [The first run](#the-first-run) with its result, add what surprised you to the table above or to the rough edges, and fix the step it belongs to.
