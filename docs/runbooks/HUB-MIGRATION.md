# Runbook: split the Mini into a hub and a worker

Move the always-on Mac Mini from one process (`dev.atr.serve`, `atr serve` default role `both`) to two processes:

- hub: LaunchAgent `dev.atr.hub`, `ATR_ROLE=hub`, its own config, `state_db`, and `listen`
- worker: the existing LaunchAgent `dev.atr.serve`, `ATR_ROLE=worker`, the existing config and port

This is an operator runbook. It does not change atr. Label rules, slots, and the end-wake are in [HUB.md](../HUB.md). Day-to-day hub commands are in [hub-and-workers.md](../hub-and-workers.md).

Do not run the live switch until the gates in [Preconditions](#preconditions) are true. Writing the hub config and the unloaded plist can happen earlier. See [What issue #211 changed](#what-issue-211-changed).

## Hosts

These names are the live fleet this runbook is for. They are not hardcoded in atr.

| Host | User | Role today | Role after this migration |
|---|---|---|---|
| Mini (`ai-stack`) | `tom` | one `dev.atr.serve`, role `both` (hub and worker) | `dev.atr.hub` role `hub`, plus `dev.atr.serve` role `worker` |
| `rs-mbp-m1` | `jerry` | worker | worker (unchanged process; upgrade when awake and idle) |
| `Rs-MBP` | `rimas` | worker by day, off at night | worker (unchanged process; upgrade only when the machine is awake and idle) |

Hub assignment stays rule-based. atr does not call an LLM to pick a worker ([hub-and-workers.md](../hub-and-workers.md), [HUB.md](../HUB.md)).

On this repo (`rimusz/agent-task-runner`) the live intake label operators use is `atr:code`. Confirm that string in the Mini's `[hub] intake_labels` before the switch. The example in [hub-and-workers.md](../hub-and-workers.md) lists `atr:go` and `atr:code`.

## What issue #211 changed

Issue **#211** added the worker-to-hub push. A worker with `[hub_report]` in its config sends `POST <hub_url>/hub/report` when a task is queued, starts, finishes or fails, and a heartbeat every `heartbeat_interval` (default `30s`). The hub stores the last report per worker, reads that worker's `/status` at once, and shows the last-heartbeat age in `atr worker list` ([HUB.md](../HUB.md#worker-reports-and-heartbeats)). Lane outcomes still come only from `/status`, and the hub still polls it every `status_poll_interval`. `[hub] listen_agent` stays parsed and unused.

The push needs an atr that has it on **both** ends (the release that contains #211; check `atr --version` against the release notes). Mixed versions keep working by polling: a newer worker gets `404` from an older hub and logs one warning, and a newer hub shows `no heartbeat yet` for an older worker.

| Step | Needs the #211 release |
|---|---|
| Read this runbook, check versions, copy plists and state aside | No |
| Draft `~/.config/atr/hub.toml` (not loaded) | No |
| Write `dev.atr.hub.plist` and leave it **unloaded** | No |
| Confirm Tailscale Serve for each worker `/status` | No |
| `atr worker add` for remote workers into the **draft** hub config, or add them after the hub is up | No. Adding them is a write to whatever config `ATR_CONFIG` points at. Do that only against the draft file, with the hub not running, or after the switch. |
| Boot out `dev.atr.serve` and bootstrap `dev.atr.hub` | No. That is the live switch. It needs the idle gate and the Nixer pause gate below. |
| `[hub_report]` in each worker's config | Yes, on that worker and on the hub. An older atr ignores the table with a `config keys` note in `atr doctor`. |
| Prove a worker by last-heartbeat age | Yes. `atr worker list` on the hub prints `· heartbeat <age> ago` per worker; `--json` has `heartbeat.age_secs` and `heartbeat.stale`. |
| Stop workers polling GitHub | Not possible, by design. A worker still polls GitHub for its own labels (`atr:<name>`, `:ios`, `:android`): the hand-over is the label. It does not poll intake labels or the hub ([HUB.md](../HUB.md#what-a-worker-only-host-still-polls)). |

Issues **#213**, **#214**, and **#215** are live host-config gaps (Slack not enabled, slot caps unset, Telegram digest and fail-only alerts unset). They do not block the process split. Do not fold those edits into the restart window unless Rimas asks. Slot admission that **is** already live is the load and memory gate from **#185** (closed): the hub skips a worker that would go over `[host]` load or memory limits and leaves the issue unclaimed with `hub waiting: …` ([HUB.md](../HUB.md), [hub-and-workers.md](../hub-and-workers.md) "Host load").

## Preconditions

All of these are required before `launchctl bootout` of `dev.atr.serve`.

1. **Nixer hub pause is over.** The pause is `E-ATR-NIXER-PAUSE`. Rimas must say, in this change window, that the pause is over. There is no atr command in this repo that reports that pause. TODO(verify): the place Rimas records "pause over" if it is not this runbook's approval thread.
2. **Mini is idle.** No running atr task and no live Nixer proof run. **No open hub cycle** either: `atr hub cycles` on the current config prints `no open hub cycles`. The new hub starts with an empty `hub-state.db`, so a cycle that is open in the old combined `state.db` would not be followed by it. (A hub *restart* on the same `state_db` does resume open lanes; this switch moves the hub to a new one.) Tasks the workers already hold are not replayed either: see [First start on an empty hub-state.db](#first-start-on-an-empty-hub-statedb).
3. **Versions.** The Mini binary already contains `atr serve --role` (PR #184). Record `atr --version` on each host you touch. TODO(verify): the installed version string on ai-stack, rs-mbp-m1, and Rs-MBP at switch time (this repo cannot see the hosts).
4. **Backups** of the plist and state (commands below) exist on the Mini before any bootout.
5. **A logged-in desktop session for the service user.** The plist sets `LimitLoadToSessionType` to `Aqua`, so the job only loads into the GUI domain of a user who is logged in at the desktop, and Cursor needs that user's login keychain. On the Mini (`tom`, auto-login) that session exists without anyone at the screen, and `launchctl` can be run over SSH against it: see [Running launchctl over SSH](#running-launchctl-over-ssh).

### Idle check (Mini, user `tom`)

Run these on the Mini as `tom` (a desktop Terminal or SSH). Paths assume the default config (`~/.config/atr/config.toml`), which is what `dev.atr.serve` uses today.

```sh
atr --version
atr status --running
atr status --json
curl -fsS http://127.0.0.1:7420/health
curl -fsS http://127.0.0.1:7420/status
```

- `atr status --running` is the running group ([USAGE.md](../USAGE.md)). An idle Mini prints no running tasks.
- `GET /health` returns JSON `ok` and `running` (in-flight count) (`src/http.rs`). Idle means `running` is `0`.
- `GET /status` is unauthenticated and includes `runner_lock` (`held` must not be a live proof) and `capabilities` ([HUB.md](../HUB.md), [REMOTE-ACCESS.md](../REMOTE-ACCESS.md)). Default listen is `127.0.0.1:7420` (`src/config/defaults.rs`).
- Also read `launchctl print gui/$(id -u)/dev.atr.serve | head -30` ([TROUBLESHOOTING.md](../TROUBLESHOOTING.md)).

TODO(verify): a single command that means "Nixer proof run" as distinct from any other running task. This repo has no such filter. Treat any `running` task, and `runner_lock.held == true`, as not idle. A Nixer proof is expected to show up as a running task on the nixer-app repo; confirm the repo name on the live `atr status` line before calling the host idle.

### Versions and backups (Mini)

```sh
atr --version
mkdir -p "$HOME/atr-hub-migration-backup"
cp -p "$HOME/Library/LaunchAgents/dev.atr.serve.plist" \
  "$HOME/atr-hub-migration-backup/dev.atr.serve.plist"
# Default state DB. An existing ~/.config/atr/state.db is reused if present
# (docs/CONFIG.md). Copy whichever file the live config's state_db points at.
atr --config "$HOME/.config/atr/config.toml" config get state_db
cp -p "$HOME/.local/share/atr/state.db" \
  "$HOME/atr-hub-migration-backup/state.db" 
cp -p "$HOME/.config/atr/config.toml" \
  "$HOME/atr-hub-migration-backup/config.toml"
```

`atr config get` is the supported reader ([CONFIG.md](../CONFIG.md)). If `state_db` prints a path other than `~/.local/share/atr/state.db`, copy that path too. `config.toml.bak` is what atr itself writes on config edits; it is not a substitute for the copy above.

Stop if `atr status --running` is non-empty, if `/health` `running` is not `0`, or if `/status` shows `runner_lock.held` true.

## Prerequisites

On the Mini, while `dev.atr.serve` is still the only job:

1. Keep the worker config at `~/.config/atr/config.toml`. After the switch its role is `worker`, so this file must not be the hub config. Remove hub intake labels from each `[[repo]] label` the worker should not claim on its own (`atr:code` on this repo). Leave the worker's own labels (`atr:<name>`, `atr:<name>:ios`, `atr:<name>:android`). [HUB.md](../HUB.md) says a separate worker service has its own config without `[hub]`, and the intake label is removed from its `[[repo]] label` by hand. Do this edit in the idle window, not days earlier, or the single `both` process will stop claiming intake before the hub exists.
2. Create `~/.config/atr/hub.toml` with its own `state_db` and `listen`. The two processes must not share either ([hub-and-workers.md](../hub-and-workers.md)). Example shape from that doc, with the worker on this host reached on loopback:

```toml
# ~/.config/atr/hub.toml
listen = "127.0.0.1:7421"
state_db = "~/.local/share/atr/hub-state.db"

# Required, even though a hub runs no tasks: copy every [[provider]] table
# from the worker config (~/.config/atr/config.toml) as it is.
[[provider]]
name = "claude"
kind = "claude"

[hub]
enabled = true
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
coding_class_label = "atr:code"
ack_timeout = "3m"
notify_agent = "nixer"

[notify.tincan]
enabled = true

[[worker]]
name = "mini"
status_url = "http://127.0.0.1:7420/status"
```

Use the live worker name already stored on the Mini if it is not `mini`. TODO(verify): live `[[worker]]` names, `status_url`s, `[hub] intake_labels`, `proof_class_label`, and `[hub.allowed_workers]` from the current single-process config. Copy those tables into `hub.toml`. Do not invent Tailscale hostnames. Remote workers stay `https://<host>.<tailnet>.ts.net/status` ([HUB.md](../HUB.md)).

**`[[provider]]` is required.** A config with no `[[provider]]` table does not load: `atr serve` exits at start, and every other command run with `ATR_CONFIG` on that file (`atr pause`, `atr doctor`, `atr worker list`) fails the same way, with

```text
config has no [[provider]] entries; order must be set in TOML
```

The hub never runs a provider, but it loads the same config as a worker, and that load refuses a file with no provider. Copy all `[[provider]]` tables from the worker config into `hub.toml` unchanged (the example above shows one; the live Mini has four). Check before the switch, with the hub not running: `ATR_CONFIG="$HOME/.config/atr/hub.toml" atr providers` must list them and not print the error.

`[notify.tincan] enabled = true` is required for the end-wake. `atr doctor` warns when it is missing ([hub-and-workers.md](../hub-and-workers.md)).

A hub with only remote workers is valid (`local = true` is not required). The Mini worker is a normal remote worker from the hub's point of view (`status_url` on `127.0.0.1:7420`).

3. Point each worker at the hub (needs the #211 release on that worker and on the hub). In the Mini **worker** config `~/.config/atr/config.toml`:

```toml
[hub_report]
hub_url = "http://127.0.0.1:7421"   # the hub's listen on this host
worker = "mini"                     # this worker's [[worker]] name in hub.toml
```

`worker` must equal the `[[worker]] name` in `hub.toml`, or the hub answers `404 unknown worker`. In this worker file also set `[hub] enabled = false` (or delete `[hub]` and its `[[worker]]` tables) in the idle window: the hub tables now live in `hub.toml` only. The table can be written before the switch: until a hub listens on 7421 the worker logs one `hub report failed` warning and keeps working. A remote worker (`rs-mbp-m1`, `Rs-MBP`) reaches the hub at the tailnet address of the hub dashboard (the Tailscale Serve mapping to `127.0.0.1:7421`; [hub-and-workers.md](../hub-and-workers.md#hub) suggests `--https=8443` when 443 already maps to the worker's 7420): `hub_url = "https://<mini>.<tailnet>.ts.net:8443"` and its own `worker` name. TODO(verify): the port chosen for the hub on the Mini. Until a remote worker has the table, the hub follows it by polling and shows `no heartbeat yet`.

4. Draft the hub plist (next section) but do not bootstrap it yet.

## Launchd steps (Mini, live switch)

`atr serve` takes `--role` with values `hub`, `worker`, or `both` (default `both`). The same values are read from the environment variable `ATR_ROLE` (`src/main.rs`: `env = "ATR_ROLE"`). Role `hub` runs the hub loop and does not run tasks. Role `worker` runs tasks and does not run the hub loop (`src/app.rs`).

The shipped wrapper `contrib/atr-serve.sh` loads `~/.config/atr/shadow.env` and execs `atr serve "$@"`. Launchd `ProgramArguments` is only that script, so the role is **not** a plist argument unless you add extra arguments. The documented way is `ATR_ROLE` in `EnvironmentVariables`. The wrapper forwards the environment. Do not put tokens in the plist ([CONFIG.md](../CONFIG.md), `contrib/atr-serve.sh`).

`atr service install` writes label `dev.atr.serve` for the default config, and for any other config path a label `dev.atr.serve.` plus 8 hex characters of the path (`src/service.rs` `launchd_label_for`). It does **not** write `ATR_ROLE` and it does **not** use the label `dev.atr.hub`. This runbook follows [hub-and-workers.md](../hub-and-workers.md): copy the plist by hand and set `Label` to `dev.atr.hub`. See [Known risks](#known-risks) for how that disagrees with `atr service restart`.

### Worker plist (`dev.atr.serve`)

Edit the existing file `~/Library/LaunchAgents/dev.atr.serve.plist` after the backup. Inside `EnvironmentVariables`, add:

```xml
<key>ATR_ROLE</key>
<string>worker</string>
```

Leave `Label` as `dev.atr.serve`. Leave `ATR_CONFIG` pointed at `~/.config/atr/config.toml` (the worker file). Leave `ProgramArguments` as `~/.config/atr/atr-serve.sh`.

### Hub plist (`dev.atr.hub`)

Copy `contrib/dev.atr.serve.plist` from the atr checkout (or copy the backup of the worker plist) to `~/Library/LaunchAgents/dev.atr.hub.plist`. Then set:

- `Label` = `dev.atr.hub`
- `ProgramArguments` = the same `atr-serve.sh` path the worker uses
- `ATR_CONFIG` = the absolute path of `hub.toml` (the template key is filled as `__ATR_CONFIG__` by `atr service install`; a hand copy must contain the real path)
- `ATR_ROLE` = `hub`
- `HOME`, `PATH`, `WorkingDirectory`, `LimitLoadToSessionType` = `Aqua`, `KeepAlive`, `RunAtLoad` stay as in `contrib/dev.atr.serve.plist`
- stdout stays `/dev/null`. stderr stays `~/Library/Logs/atr.boot.err` only if you accept both jobs sharing that boot file. TODO(verify): use a distinct stderr path such as `~/Library/Logs/atr.hub.boot.err` so a hub boot failure is not mixed with the worker. The template has a single path; atr does not define a second one.

Ports:

| Process | listen | LaunchAgent |
|---|---|---|
| Worker | `127.0.0.1:7420` (default, already serving `/status`) | `dev.atr.serve` |
| Hub | `127.0.0.1:7421` (example in [hub-and-workers.md](../hub-and-workers.md)) | `dev.atr.hub` |

Keep both on loopback. Tailscale Serve, if used, proxies to loopback. Do not bind `0.0.0.0` ([HUB.md](../HUB.md)).

### Bootout and bootstrap

Only in the idle window, after the backups. A desktop Terminal works, and so does SSH on a Mini with a logged-in desktop session ([Running launchctl over SSH](#running-launchctl-over-ssh)):

```sh
# Stop the combined process. The plist file stays on disk.
launchctl bootout "gui/$(id -u)/dev.atr.serve"

# Worker comes back as role worker (ATR_ROLE in the plist).
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.atr.serve.plist"
launchctl enable "gui/$(id -u)/dev.atr.serve"
launchctl kickstart -k "gui/$(id -u)/dev.atr.serve"

# Hub. bootstrap is what atr's own installer runs (src/service.rs).
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.atr.hub.plist"
launchctl enable "gui/$(id -u)/dev.atr.hub"
launchctl kickstart -k "gui/$(id -u)/dev.atr.hub"
```

`bootout` / `bootstrap` with the plist path is what `install_launchd` runs. `bootout gui/<uid>/<label>` is what `uninstall` and `stop_legacy_launchd` run. Both forms appear in `src/service.rs`.

**If `bootstrap` right after `bootout` fails with rc 5, retry once.** On the Mini on 2026-12-04, `bootstrap` of `dev.atr.serve` straight after its `bootout` returned rc 5 (`Input/output error`), and the same line a few seconds later succeeded. launchd was most likely still removing the job. Wait a few seconds and run the same `bootstrap` line again. If the retry fails too, stop and read `launchctl print "gui/$(id -u)/dev.atr.serve"`: a job that is still listed has not been booted out yet.

```sh
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.atr.serve.plist" \
  || { sleep 5; launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.atr.serve.plist"; }
```

### Running launchctl over SSH

The Mini is headless, but `tom` is logged in at the desktop (auto-login), so the user's GUI domain `gui/$(id -u)` (`gui/502` on ai-stack) exists and has an Aqua session with the login keychain unlocked. `launchctl bootstrap "gui/$(id -u)" <plist>` run over SSH loads the job into that domain, not into the SSH session:

- The job runs with `managername = Aqua` (`launchctl print "gui/$(id -u)/<label>" | grep -i managername`), which is what `LimitLoadToSessionType` = `Aqua` asks for.
- The job can reach the login keychain. Checked on ai-stack on 2026-12-04 with a throwaway Aqua LaunchAgent bootstrapped over SSH: its keychain probe exited 44 (item not found), so the keychain was reachable and not locked. The throwaway job was then booted out.

So on this Mini the whole switch can be done over SSH. Always name the domain as `gui/$(id -u)`, as in the commands above.

This does not hold on a Mac where the service user is **not** logged in at the desktop: that user has no `gui/<uid>` domain to load an Aqua job into, and `bootstrap` fails. Log that user in at the desktop first (or turn on auto-login) and then run the same commands. What still does not work over SSH is anything that needs the keychain **in the SSH shell itself**, such as `atr doctor` reading the Cursor login ([TROUBLESHOOTING.md](../TROUBLESHOOTING.md)); the running service is not affected by that.

### First start on an empty hub-state.db

The new hub starts with an empty `hub-state.db`, while its workers still list old tasks on `/status`. The hub does not replay them: on its first good read of each worker it records every task that worker shows as history, opens no cycle for them and sends no end-wake ([HUB.md](../HUB.md#first-start-on-a-new-state-db)). Expect these log lines and nothing else about old lanes:

```text
hub: started; no in-flight lanes in the state db
hub: new state db; tasks a worker already shows are recorded as history and not adopted or woken for (start once with --import-history to adopt them)
hub: first read of this worker; its existing tasks are recorded as history, no cycle or wake for them until their status changes worker=mini tasks=13 in_flight=0
```

There must be no `hub: observed lane` and no `hub: end-wake sent` line for a task that was on a worker before the hub started, and `atr hub cycles --all` prints no cycle for one. A recorded task is followed again once its status changes (it runs again), and tasks that start after the first read are followed as usual.

On v0.1.75 this was different: the first start adopted every task that was live or updated in the last 24 hours and sent end-wakes for them (#234). Do not pass `--import-history` during this migration; that flag asks for the old behaviour on purpose.

`atr hub reset` is not a way to quiet a hub after such a replay: it drops the issue's lane rows **and** its wake record, so a task that is still `needs_attention` on a worker can be adopted and woken for again on the next poll.

Check both jobs:

```sh
launchctl print "gui/$(id -u)/dev.atr.serve" | head -30
launchctl print "gui/$(id -u)/dev.atr.hub" | head -30
```

`atr service restart` with no `ATR_CONFIG` restarts `dev.atr.serve` only (`restart()` uses the default config path). It will not restart `dev.atr.hub`. Restart the hub with the `launchctl kickstart` line above.

Do not run `atr service install --legacy-label dev.atr.serve` as part of this switch. `--legacy-label` boots that job out and **deletes** its plist (`src/service.rs` `stop_legacy_launchd`).

## Verification

Order:

1. **Hub `/status`.** From the Mini:

```sh
curl -fsS http://127.0.0.1:7421/health
curl -fsS http://127.0.0.1:7421/status
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr doctor
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker list
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr status
```

`/health` on 7421 is the hub process (`ok: true`). `/status` on 7421 is the hub's own status. Hub mode adds `hub_placement` on the hub's `/status` ([HUB.md](../HUB.md)). `atr doctor` adds hub lines (workers reachable, tincan, intake labels, allowed workers) ([hub-and-workers.md](../hub-and-workers.md)).

2. **Worker visible, with a heartbeat.** `atr worker list` (with `ATR_CONFIG` on the hub file) should show the Mini worker `up`, with `running 0` before the test task, plus `auth ok` when GitHub auth on that worker is ok, and its heartbeat. The text form is `[up, running N, auth <level>] … · heartbeat 12s ago` (`src/worker_cmd.rs`). JSON (`atr worker list --json`) has `reachable`, `running`, `github_auth`, `version`, `slots`, and `heartbeat` (`age_secs`, `stale`, `interval_secs`, `last_event`, `reports`; `null` when the worker never reported).

- `· heartbeat <N>s ago` with N under about 30: the worker's `[hub_report]` reaches the hub.
- `· no heartbeat yet`: that worker has no `[hub_report]`, runs an older atr, or its `hub_url` / `worker` is wrong. On the worker, `atr status` prints `hub report: as <name> to <url> — FAILING (…)` with the reason, and `atr doctor` has a `hub report` line.
- `· heartbeat LATE …`: it reported before and has missed three intervals.

```sh
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker list
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr status          # hub heartbeats: mini heartbeat 12s ago …
ATR_CONFIG="$HOME/.config/atr/config.toml" atr status       # hub report: as mini to http://127.0.0.1:7421/hub/report — last ok 12s ago
curl -fsS http://127.0.0.1:7421/status | python3 -c 'import json,sys; [print(h["worker"], h["age_secs"], h["stale"]) for h in json.load(sys.stdin)["hub_heartbeats"]]'
```

A missing heartbeat does not block the migration: lanes are still followed by the `/status` poll. Fix it before relying on fast outcomes.

The worker's own status is still:

```sh
curl -fsS http://127.0.0.1:7420/health
curl -fsS http://127.0.0.1:7420/status
```

3. **One test task, end to end.** After both curls succeed and `atr worker list` shows the Mini worker `up`:

```sh
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr hub cycles
```

Then have a human apply the intake label `atr:code` to one scratch issue in `rimusz/agent-task-runner` (or a repo already listed in `[hub] repos` / the worker's `[[repo]]`). The hub claims on its poll (`poll_interval` default `60s`) by one `gh issue edit` that swaps in the worker label ([HUB.md](../HUB.md)). The ack is a task for that lane on the worker's `/status`, within `ack_timeout` (default `3m`, checked on the status poll, default `2m`).

Watch:

```sh
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr hub cycles
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker list
curl -fsS http://127.0.0.1:7420/status
ATR_CONFIG="$HOME/.config/atr/config.toml" atr status --running
```

Pass means: the cycle shows the Mini worker, the worker `/status` shows the task, the task reaches a terminal state, and `atr hub cycles` no longer shows it open (or shows it passed). With `[hub_report]` on the worker, `atr worker list` on the hub shows `last report start <key>` and then `finish <key>` within seconds of each step, without waiting for the 2 minute poll. A missing ack is the hub's job to reassign or release after `ack_timeout` ([hub-and-workers.md](../hub-and-workers.md)).

TODO(verify): which scratch issue number Rimas wants used, and whether `[hub] repos` on the live hub config includes `rimusz/agent-task-runner`. If `repos` is set and this repo is absent, the hub will not route it.

`atr add` enqueues a local task on the process whose config you pass. It does not exercise hub label routing. Use it only as an extra worker check, with the worker config:

```sh
ATR_CONFIG="$HOME/.config/atr/config.toml" atr add "reply with the single word hub-migration-ok" --repo <worker-repo-name>
```

`--repo` is a configured `[[repo]]` name ([USAGE.md](../USAGE.md)). TODO(verify): a worker repo name that is safe for a one-line local task on the Mini.

## Rollback to a single process

Do this if the hub `/status` fails, the worker does not come back `up`, or Rimas says to stop. Idle is not required to roll back, but a running task will be interrupted by `kickstart -k` the same way any service restart interrupts it. Prefer an idle worker (`atr status --running` empty on the worker config) when you can wait.

```sh
launchctl bootout "gui/$(id -u)/dev.atr.hub" || true
# Restore the pre-change worker plist (no ATR_ROLE, so the default role is both).
cp -p "$HOME/atr-hub-migration-backup/dev.atr.serve.plist" \
  "$HOME/Library/LaunchAgents/dev.atr.serve.plist"
# Restore worker config if intake labels were removed.
cp -p "$HOME/atr-hub-migration-backup/config.toml" \
  "$HOME/.config/atr/config.toml"
launchctl bootout "gui/$(id -u)/dev.atr.serve" || true
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/dev.atr.serve.plist"
launchctl kickstart -k "gui/$(id -u)/dev.atr.serve"
curl -fsS http://127.0.0.1:7420/health
atr status
```

Leave `dev.atr.hub.plist` on disk unloaded, or move it into the backup directory. Do not delete `hub-state.db` until Rimas says the rollback is final. The worker `state_db` was not replaced by this runbook; the backup copy is only for disaster recovery. Restoring an old `state.db` over a file that has moved on is a data rollback, not part of the process rollback. TODO(verify): Rimas's choice if a task was claimed during the failed window and the GitHub labels need a manual `atr hub reset` equivalent on the single process (hub tables would be in `hub-state.db`, not the worker DB).

Default role with `ATR_ROLE` unset is `both` (`src/main.rs` `default_value = "both"`). The restored plist from before this change has no `ATR_ROLE`, so the one job is hub and worker again, provided `[hub] enabled = true` is still in the restored `config.toml`.

## Per-host order

The **live split** happens on the Mini first, and only there. M1 and Rs-MBP stay workers. Do not start the Mini `bootout` until that host is idle and the Nixer pause gate has been said by Rimas.

1. **Mini (`ai-stack`, user `tom`).** Backups, idle check, plist split, verification, one test task. Hub and worker are both on this machine after this step.
2. **`rs-mbp-m1` (user `jerry`).** No role split. When the machine is awake and `atr status --running` is empty, upgrade atr so the worker matches the hub's version, then `ATR_CONFIG=<hub.toml> atr worker list` from the Mini shows it `up`. Drain first if the hub is already assigning to it:

```sh
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker drain --name <m1-worker-name>
# on the M1, when idle:
atr upgrade
# on the Mini hub config:
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker undrain --name <m1-worker-name>
```

`atr worker drain` is "no new lanes; in-flight lanes finish" ([hub-and-workers.md](../hub-and-workers.md)). TODO(verify): the live `[[worker]] name` for the M1 (the doc's example name is `m1`).

3. **`Rs-MBP` (user `rimas`).** Same worker upgrade, only when the machine is awake and idle. It is off at night. If `daytime_only` is set, the hub already skips it outside `window` (empty window means `08:00-20:00`, `src/hub_config.rs`). Do not wake the machine for this migration. TODO(verify): whether the live Rs-MBP worker entry sets `daytime_only` and `window`.

A later **release** still covers all three hosts. Upgrade a host only when it is awake and idle. After the split, [hub-and-workers.md](../hub-and-workers.md) "Upgrade order" is: drain each worker, wait until `atr worker list` shows running 0, `atr upgrade` on that worker, undrain, and upgrade the **hub last**. `atr upgrade` calls `service::restart()` for the default config path unless `ATR_CONFIG` points elsewhere (`src/upgrade.rs`). On the Mini that restarts `dev.atr.serve` (the worker), not `dev.atr.hub`. After `atr upgrade` on the Mini, kickstart the hub by hand:

```sh
launchctl kickstart -k "gui/$(id -u)/dev.atr.hub"
```

TODO(verify): run the Mini `atr upgrade` only when the worker is idle. A hub-only binary update still needs that kickstart. The doc line "a hub restart is safe at any time: lanes persist" refers to hub SQLite (`hub_lanes`, `hub_wakes`, `hub_notes`, `hub_events`), not to killing a worker mid-task.

## Known risks

- **The dashboard address changes with the split (#209).** In role `worker` the Mini's port 7420 serves no page; the hub's port (7421) serves the one dashboard for every worker. Whatever Tailscale Serve maps to 7420 today keeps `/status`, `/mcp` and the write routes, but `/` there answers 404. Put the hub's port on the tailnet too (for example `tailscale serve --bg --https=8443 http://127.0.0.1:7421`) and set `[dashboard] public_url` in the hub config, so Telegram `/ui` sends the new address. Before the split (role `both`) `/` on 7420 is already the hub dashboard and this machine's own page is `http://127.0.0.1:7420/machine`. See [hub-and-workers.md](../hub-and-workers.md#who-serves-what).
- **Heartbeats need the #211 release on both ends.** With it, a worker that stops reporting shows `heartbeat LATE` in `atr worker list` after three missed intervals (90 seconds at the default). The heartbeat is a display and a doorbell only: a lane still fails or moves after 3 missed `/status` polls (`status_poll_interval` default `2m`; [hub-and-workers.md](../hub-and-workers.md)), never because a heartbeat is late. Without `[hub_report]` on a worker, that worker shows `no heartbeat yet` and is followed by polling alone.
- **Hub restart with lanes in flight.** Safe: the hub reads its open lanes back from `hub-state.db` on start (log line `hub: started; resuming in-flight lanes from the state db: …`) and a worker keeps the reports it could not deliver. This is about the hub process only; restarting a worker still interrupts its running task.
- **`dev.atr.hub` vs `atr service restart`.** Hand label `dev.atr.hub` matches the operator doc. `launchd_label_for` would name a non-default config `dev.atr.serve.<8 hex>` and `atr service install` would also omit `ATR_ROLE`. `atr upgrade` / `atr service restart` will not kickstart `dev.atr.hub`. Use `launchctl kickstart` for the hub until those agree. TODO(verify): whether Rimas wants a follow-up code change so `atr service install` can emit label `dev.atr.hub` and `ATR_ROLE`.
- **Two serves.** [CONFIG.md](../CONFIG.md) says two copies of `atr serve` must not run. [hub-and-workers.md](../hub-and-workers.md) says the opposite for a split, if `state_db` and `listen` differ. This runbook follows the hub doc. Sharing either file will corrupt state or fail the bind.
- **Intake gap.** Removing `atr:code` from the worker `[[repo]] label` before the hub is up means nothing claims new issues. Do that edit in the same idle window as the bootout, not before.
- **Worker poller still watches its own labels.** A leftover intake label on the worker can start work beside the hub. [HUB.md](../HUB.md) says the poller on a host with `[hub] enabled` ignores hub intake labels for a hub-routed repo. The worker config should not have `[hub] enabled`, so that guard is not on the worker. Remove the intake label by hand.
- **Ack timeout is coarse without reports.** The ack is checked at the status poll, so for a worker without `[hub_report]` the wait is `ack_timeout` rounded up to the next poll (default `3m` and `2m`). A reporting worker's new task is seen within seconds.
- **Load gate (#185) can refuse the test task** with `hub waiting: … no worker under limits` even when the process split is fine. Read `atr status` on the hub config before treating that as a failed migration.
- **Rs-MBP asleep** is normal. Do not treat it as a failed worker overnight if `daytime_only` is set. If it is enabled and not `daytime_only`, an unreachable `/status` fails lanes after 3 polls.
- **Rollback does not rewind GitHub labels** that the hub already wrote. `atr hub reset <owner/repo>#<n>` drops hub rows and leaves labels ([hub-and-workers.md](../hub-and-workers.md)). Run it with `ATR_CONFIG` on `hub.toml` before booting the hub out, if you need a clean issue.
- **Secrets.** `shadow.env` stays on the host. Do not print it, and do not copy it into the backup directory if that directory is synced. The plist backup contains no tokens when the plist matches `contrib/dev.atr.serve.plist`.
- **SSH.** `launchctl bootstrap "gui/$(id -u)" …` over SSH is fine on a Mini whose service user is logged in at the desktop: the job runs in that user's Aqua session with the login keychain ([Running launchctl over SSH](#running-launchctl-over-ssh)). It fails on a Mac with no desktop login for that user.
- **`bootstrap` rc 5 straight after `bootout`.** `Bootstrap failed: 5: Input/output error` right after booting the same label out is launchd still removing the job. Retry once after a few seconds.
- **Hub config without `[[provider]]`.** The hub exits at start with `config has no [[provider]] entries; order must be set in TOML`, and so does every command run on that config. Copy the worker's `[[provider]]` tables into `hub.toml` first.
