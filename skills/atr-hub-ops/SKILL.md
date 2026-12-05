---
name: atr-hub-ops
description: Install, operate and recover atr's hub and workers (rimusz/agent-task-runner hub mode) — add/drain/remove workers, upgrade order, check lane health, fix a stuck cycle, no source reading needed.
---

# atr-hub-ops

For an agent maintaining an installed atr hub and its workers. Full guide: `docs/hub-and-workers.md`; label and outcome rules: `docs/HUB.md`. Developing atr itself is `skills/atr-dev/SKILL.md`; general operation is `skills/atr/SKILL.md`.

## Model

- Hub = one `atr serve --role hub` (or `ATR_ROLE=hub`): claims labelled issues, picks a named worker, writes its label, follows its `/status`. Runs no tasks.
- Worker = `atr serve` (`--role worker` or `both`) on each runner host; own token, own `/status`.
- A worker with `[hub_report] hub_url` + `worker` pushes task reports (queued, started, finished, failed) and a heartbeat every 30s to the hub's `POST /hub/report`. A task report makes the hub read that worker's `/status` at once; outcomes still come only from `/status`, and the `status_poll_interval` poll stays as the safety net. A worker-only host still polls GitHub for its own labels (the hand-over is the label); it never polls intake or the hub.
- The ack is a task appearing in the worker's `/status`. No ack within `[hub] ack_timeout` (3m) reassigns the lane once (recording `hub_events` and notifying `notify_agent`) or releases its label and fails it; 3 missed polls fail/move it too.
- Open cycles older than `[hub] cycle_max_age` (6h) close as `expired` and release labels; label changes or new PR head SHAs supersede the open cycle and start a fresh one.
- Only open issues/PRs: one that GitHub has merged or closed is never claimed, a task left on a worker for it is not adopted, nothing is retried, moved or end-woken. An open cycle whose issue is merged or closed is dropped (`issue_closed` in `hub_events`, no wake, labels untouched). So "no end-wake and no cycle" for a merged PR is intended; the leftover task stays on its worker (`atr cancel <key>` there). `gh` failing is never read as closed: nothing new is adopted until GitHub answers, held cycles go on.
- Hub state (lanes, wakes, events, worker heartbeats) is in its SQLite DB; restarting the hub is safe. On start it logs `hub: started; resuming in-flight lanes …` and follows every open lane on.
- One dashboard: the hub's `/` shows every machine (up/down/draining, last heartbeat, free slots, what it runs), every task grouped Running / Waiting / Held / Stuck / Done today with a plain reason, and provider usage. It is built only from each worker's `/status`. `--role worker` serves only its own small page, `http://127.0.0.1:<port>/` on that host (never on the tailnet); a hub's own machine page is `/machine` on that host only.

## Install

1. Worker host: `atr init`, add repos with the worker's labels (`atr:<name>`, `:ios`, `:android`), `atr service install --role worker` (writes `ATR_ROLE=worker`; a bare install picks it when `[hub_report] hub_url` points at another machine), and expose only `/status` on the tailnet: `tailscale serve --bg --https=443 --set-path /status http://127.0.0.1:7420/status` (loopback `listen`). Nothing else has to be reachable from the hub.
2. Hub host: `atr service install --dry-run`, then `atr service install`. It writes `~/.config/atr/hub.toml` from `config.toml` (own `listen`, own state folder, `[hub] enabled = true`, this host's worker as a `[[worker]]` on loopback), turns the hub off in `config.toml`, and installs `dev.atr.hub` (`ATR_ROLE=hub`) and `dev.atr.serve` (`ATR_ROLE=worker`), the worker first. It refuses while the worker has work or the old process follows a hub cycle, saves a backup, and `atr service unsplit` undoes it. A stored `atr pause` (and a host that never ran a hub) starts the hub paused: `ATR_CONFIG=~/.config/atr/hub.toml atr resume`. Then add the other workers to `hub.toml` (`ATR_CONFIG=~/.config/atr/hub.toml atr worker add …`), each with `status_url`, and set `[notify.tincan] enabled = true` there. Every hub command below needs `ATR_CONFIG=~/.config/atr/hub.toml`. Details: `docs/hub-and-workers.md#install`, `docs/runbooks/HUB-MIGRATION.md`.
3. Each worker: `[hub_report] hub_url = "<hub listener URL>"` and `worker = "<its [[worker]] name>"` (on the hub's own host `http://127.0.0.1:<hub port>`), then restart or SIGHUP it.
4. Hub dashboard on the tailnet: `tailscale serve --bg --https=443 http://127.0.0.1:<hub port>` on the hub host (`--https=8443` when the worker on that host already uses 443), and `[dashboard] public_url` set to that address in `hub.toml` (Telegram `/ui` and the `/help` Dashboard button send it: the bot is in the worker, and it reads the link from the `hub.toml` beside its config; the worker's own `public_url` only counts when `hub.toml` has none; no worker restart after a change). The same address is the `hub_url` of the workers on other hosts.
   Every hub key is in `config/example.toml` as a commented example line with a plain-word comment, grouped by the file it goes in (`hub.toml`: `[hub]`, `[[worker]]`, `[hub.allowed_workers]`, `[hub.cost.*]`, `[hub.router]`, `[shared_config] serve`; the worker's `config.toml`: `[hub_report]`, `[shared_config] hub_url`, `[dashboard] worker_page`). A config written by `atr init` carries the same lines. Reference: `docs/CONFIG.md`, Hub mode.
5. Verify: `atr worker list` (each worker up, auth ok, `heartbeat … ago`, `slots testing x/y, coding x/y, …`), `atr doctor` (`host slots` and one `hub slots <worker>` per remote worker; `no caps set` means that host's `[host] max_*` caps are all 0, set them there with `atr config set host.max_coding <n>` and the other keys), and the hub page: the top line says `All good` and every machine card has a heartbeat a few seconds old.

## Daily commands

```sh
atr worker list [--json]
atr worker add --name <n> --status-url <https url>     # checks /status first
atr worker drain --name <n> | undrain --name <n>
atr worker remove --name <n>
atr hub cycles [--all] [--json]
atr hub reset <repo>#<n>
atr config shared [--json]                              # shared class lists + repo list, version, worker drift
atr config class set <label> <providers…> [--strict]    # hub: edit a shared class list
atr config pull                                         # worker: pull the hub's lists now
atr slots [--json]                                      # worker: worktree slots in use, and finished tasks still holding one
atr slots release <task>                                # worker: free a held slot; its work is saved under refs/atr/leftover/ first
atr service restart --only hub                          # hub host: restart just the hub; never interrupts a task
```

On a host with two services every `atr worker …`, `atr hub …` and hub-side `atr config shared|class` line needs `ATR_CONFIG=~/.config/atr/hub.toml` in front; with the default config they read the worker's `config.toml`, where the hub is off. `atr slots` and `atr config pull` are worker commands (default config). An edit writes `<file>.bak` beside the file (`hub.toml.bak`) and SIGHUPs that process.

Telegram (owner chats; changes ask Confirm): `/workers`, `/worker add|drain|undrain|remove`, `/hub cycles|reassign <owner/repo> <issue>|reset <owner/repo> <issue>`, `/status` (includes **Other hosts** with each remote worker's active/held/needs-you tasks and links, or `unreachable`), and `/approve <key>` (keeps agent test edits on a `needs_attention` task and re-runs). Alerts are 3–6 line plain-words cards with `Why:` and `Next:` commands (deduped for 6h per task+state; set `[telegram] alerts = "failures"` for fail-only mode and `daily_summary = "04:00 UTC"` for a morning digest).

## Upgrade order

drain every worker → wait until idle (`atr worker list` running 0) → `atr upgrade` on it → undrain → next worker → hub last.

`atr upgrade` and `atr service restart` restart both services of a host, the worker first and the hub last, and refuse while its worker has running, queued or open-session work (nothing is touched). `atr upgrade` does not rewrite installed plists or units: when a new atr changed what goes into them, run `atr service upgrade` on that host afterwards (`--dry-run` first). Same order, same idle check, role and config kept, the old file kept as `<file>.bak`, both state dbs saved to `~/.local/share/atr/service-upgrade-backup/` first; a file that is up to date is left alone and its service keeps running. `atr service uninstall` removes those `.bak` copies with the services. `atr service restart --only hub` restarts just the hub and never interrupts a task; `atr upgrade --no-restart` swaps the binary only. Never `launchctl kickstart` by hand, and never `--legacy-label dev.atr.serve` / `dev.atr.hub`.

State dbs (#283): `atr upgrade` saves the worker's `state.db` and the hub's `hub-state.db` (with both configs) under `~/.local/share/atr/backup/`, prints each backup file, and `atr rollback` restores all of them. The new atr also copies a db to `<db>.schema-<n>.bak` beside it before it migrates it, whichever way it was installed. An atr that meets a db of a newer schema refuses it (`atr <version> needs state db schema <n>, but <db> is schema <m>`; `FAIL state db` in `atr doctor`): upgrade atr again, or put the copy back. `atr --allow-newer-db doctor|status|tasks` reads such a db without changing it. atr 0.1.75 and older neither save the hub's db nor refuse a newer one. `docs/hub-and-workers.md#upgrade-order`.

Reboot of a Mac host: the LaunchAgents are Aqua-only, so they start at the desktop login and not before. A Mac nobody logs in to needs automatic login (`defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser` prints the user; `atr doctor` warns with `desktop login` when it is off). A task that was running when the worker stopped is queued again once at the next start; the hub follows its lane on.

## Diagnose

0. Hub dashboard (`atr ui` on the hub host, which opens the hub's port and prints `the hub dashboard …, from …/hub.toml`, or its tailnet address; on a worker-only host `atr ui` opens the worker's small page and prints the hub's address; JSON at `/hub.json`): the top line (`All good` / `Needs attention` / `Down`) lists what is wrong; a `Down` card's **Details** shows why the last `/status` read failed; **Stuck** lists what needs someone. `curl -s http://127.0.0.1:<hub port>/hub.json | jq .overall` gives the same answer to a script. It is `Needs attention` also for a `Limited` machine (GitHub intake off: the hub can hand it nothing) and for issues no machine can take while things stay as they are (`2 issues cannot be taken by any machine: …`); `atr status` shows such a wait as `hub waiting: owner/repo#N — no worker can take it (…)`, and one that only waits for room as `no worker under limits (…)`.
1. `atr worker list` — down/unreachable/auth fail/draining/slots, plus `heartbeat <age> ago, last report <kind> <task>`. `heartbeat LATE` or `no heartbeat yet`: that worker is not reporting; on it run `atr status` (`hub report: … FAILING (…)`) and `atr doctor` (`hub report`). `404 unknown worker` = wrong `[hub_report] worker`; `404 … not a hub` = wrong `hub_url` or an older hub. Lanes are still followed by polling.
2. `/hub cycles` (Telegram) or `atr hub cycles` — each lane's worker, state, detail (`no ack`, `moved from …`, `worker … unreachable`) and `[route_reason]`.
3. `atr tasks <key>` and `dashboard.json` (`route_reason`, `hub_routing`, `hub_placement`) — inspect the one-line smart-router decision (tier, quota windows checked, host load, or wait reason when all workers are over limits).
4. Lane stuck `assigned`: wait `ack_timeout`, else check the worker's `[[repo]] label`, the GitHub labels exist, and `curl <status_url>`.
   Issue never claimed: `atr status` prints `hub waiting: owner/repo#N — …` with one reason per worker that may take the issue; those are what it waits for. It reads the line from the running hub: with the hub stopped it says `hub workers: unknown (atr serve does not answer on <listen>: …)`. The hub dashboard (**Waiting**) and `curl -s http://127.0.0.1:<hub port>/status | jq .hub_placement` have the same reason. `GitHub intake off`, `has no [[repo]] for owner/repo` and `does not watch atr:<name> on owner/repo` mean that worker's own poller would never start the task (fix its `[github]` / `[[repo]] label`); `not allowed for owner/repo <class>: <names>` at the end lists the workers `[hub.allowed_workers]` keeps off that repo: they are never why it waits, whatever state they are in.
5. Stuck cycle (issue never re-claimed): `atr hub reset <repo>#<n>` or `/hub reset <owner/repo> <issue>`, then re-apply the intake label.
6. Move a running lane: `/hub reassign <owner/repo> <issue>`; the old task keeps running until cancelled on its host.
7. Never copy a worker token to the hub; never edit `hub_lanes` by hand when `/hub reset` does it.
8. A new hub is silent about tasks that were already on a worker: intended. On a new `state_db` the first read of each worker records its tasks as history (log `hub: first read of this worker; …`); a recorded task is followed only once its status changes. `atr serve --role hub --import-history` (one start only) adopts them instead and can send end-wakes for them. A hub config needs a `[[provider]]` table or it does not start (`config has no [[provider]] entries`).
9. A worker answers 404 at `/` from another machine or through Tailscale Serve: intended. On that host `http://127.0.0.1:7420/` is the worker's own small page (up or draining, load, slots, what runs now, last heartbeat to the hub) and `curl http://127.0.0.1:7420/status` must still answer. `/machine` is 404 unless `[dashboard] worker_page = true` (full page, local only).
10. A task on a worker stays `queued` with `waiting for a worktree slot: held by <task> (<reason>)`: a finished task there still has undelivered work in its worktree and keeps the slot. The new task moves to the next provider its class list allows; with a model pin or no other provider it waits. On that worker: `atr slots`, then deliver the holder's work or `atr slots release <task>` (nothing is lost).
11. A coding lane is `failed` and its detail starts with `passed with nothing delivered`: the run ended green and nothing reached GitHub. A coding lane passes only when a pushed commit or a pull request exists for the task's branch. `… uncommitted files in the worktree` / `… unpushed commit and no pull request` / `no commit past <base> …`: on the worker the task is `needs_attention` with the same line and its worktree is kept (`atr tasks <key>` shows the path); fix what stopped the commit, the push or `gh pr create` (the worker's log names it) and `atr retry <key>`, or deliver by hand from that worktree. `… in the worktree (the task's output is reply)`: the worker's task only replies and is `waiting` there with its edits uncommitted (`/status` `tasks[].undelivered`); `atr add --key <key> --output pr "deliver the work"` there. Do not re-label the issue to get a pass: the same task would end the same way.
12. A worker is `[draining]` and gets nothing: someone ran `atr worker drain`. Its own page says `Draining`. `atr worker undrain --name <n>` when its upgrade is done.
13. A service that loads and exits at once (macOS): its reason is in `~/Library/Logs/atr.boot.err` (worker) or `atr.hub.boot.err` (hub). That file is the service's stderr, so after a start it also gets a copy of every log line; atr cuts it at 1 MiB and keeps the older part as `<file>.1`. `atr doctor` prints a `boot log` line per installed LaunchAgent (`boot log (hub)` for the hub's) and warns over 2 MiB: the running atr is from before this limit (`atr service restart` fixes that), or the service is stopped. Details: `docs/CONFIG.md`, Service stderr file. launchd tries such a service again every 10 seconds (`ThrottleInterval`) and gives a stopping one 60 seconds before it kills it (`ExitTimeOut`; 60 is the most launchd applies, and a plist without the key gets 5); `atr doctor` warns with `launchd keys` when an installed plist is from before these keys, and `atr service install` on that host writes them (the worker is reloaded only when idle).
14. No usage bars: the worker's plan meters come from its `/status` (refreshed in the background at most every five minutes); an older worker, `ATR_PLAN_USAGE=off`, or a CLI with no plan meter shows none.

## Pre-release rehearsal

Before a release that touches the hub, the workers, reports, placement or the service split, run the commit as a temporary hub and temporary workers on real machines: `docs/runbooks/PRE-RELEASE-HUB-REHEARSAL.md`. Follow it step by step; do not improvise.

- **Safety first.** Never touch the live atr, its services (`dev.atr.serve`, `dev.atr.hub`) or `~/.config/atr` on any machine. Record the live atr's pid and start time before, compare after. Everything lives under `/tmp/atr-reh-<name>/`, on ports 17500 to 17519 only, with a temp `HOME` and `--config` on every command (the runbook's `start`, `stop` and `A` helpers). No real GitHub, Slack, Telegram or agent, no secret, no push, no merge. A worker that listens on `0.0.0.0` is on the local network too: only on a network you trust. Clean up and prove it.
- **Shape.** The lead machine runs the temp hub (on its tailnet address, not loopback) and the one fake GitHub (`tests/fixtures/fake-gh-hub.sh`); each worker's `gh` is a small shim that sends its arguments to the lead. Check the shim's sha256 and read it before `chmod +x`. Agents are `tests/fixtures/fake-agent.sh` with `success 90`.
- **Eight scenarios**, each with an expected result and how to see it: a hub on an empty state db replays nothing; workers register with heartbeat ages and show on the one dashboard; placement (`[hub.allowed_workers]`, a worker with GitHub intake off makes the hub wait with the reason); merged and closed issues are left alone; the hub is killed mid-task and resumes with one end-wake; a drained worker says `Draining` on a page that is 404 from the tailnet; held worktree slots; the hub is down and the workers carry on.
- **Relay.** Agents on different machines cannot message each other: a person or a bot relays, or you use plain files.
- **Write down** per scenario the UTC time (Dubai in brackets), the lines as printed with the machine they came from, and `PASS` or `FAIL`. A surprise that did not fail a scenario becomes an issue and a line under the runbook's known rough edges (the first run, 2026-12-04, passed 8 of 8 and found eleven, all fixed on `main` since; the runbook's table says which change fixed which).
- **End.** The GO / NO-GO list: all eight pass, live atr untouched on every host, clean-up verified. It does not cover real launchd services on the live hosts, real GitHub, real Slack or Telegram, or real agents.

## Keep a repo on named workers

`[hub.allowed_workers]` on the hub, keyed by `[[repo]]` name or GitHub slug (or a class: `coding`, `proof`, `research`), value = worker names. The repo must also be in `[hub] repos` (or `repos` empty). Example: `atr = ["rsmbp"]`, `nixer-app = ["mini", "m1"]`. An issue of a listed repo waits rather than spill onto another worker. `atr worker list` prints `allowed: <repo> -> <workers>` and `allowed: warning: …` for a key or name that cannot work; `atr doctor` warns the same (`hub allowed_workers`). On the hub host the poller ignores hub intake labels of a hub-routed repo. Recipe: `docs/hub-and-workers.md#keep-a-repo-on-named-workers`.

## Smart router

- Built into the hub (`[hub.router]`, on by default when `[hub] enabled = true`; optional `[hub.router.tiers]` overrides): chooses provider, model, and worker from **difficulty tier** (`easy` / `normal` / `hard`), **quota left in every window** (`5h`, `7d` / `weekly`; `unknown` is never skipped), and **host load** (#185 `load_per_core`, free memory, heavy cap).
- **Spark first for easy work:** `easy` / monitoring / `research` tasks promote `spark` (DeepSeek) first within what the class list allows; `hard` / coding keeps the class list order; retries escalate one tier (`easy` -> `normal` -> `hard`).
- **`agy` chain:** `gemini-pro-orchestrator-neon` (Gemini) -> `claude-sonnet-5-5-medium` -> `claude-opus-5-5-medium` -> next provider; no OpenAI models.
- **Strict pins win:** `provider:`/`model:` labels, `--provider`, and `--model` bypass the router and record `strict pin: ... (router bypassed; ...)`.
- Every decision records a one-line reason in `atr tasks <key>`, `atr hub cycles`, `/status`, and `dashboard.json` (`route_reason` and `hub_routing`).

## Shared config (same provider and repo lists everywhere)

Off unless `[shared_config]` is set. Full guide: `docs/hub-and-workers.md#shared-config`.

- **Hub** (`[shared_config] serve = true`): publishes at `GET /shared-config` its `[labels.<name>]` class lists (`providers`, `strict`, `priority`), its hub-routed `[[repo]]` list (`name`, `github`, `notify_agent`) and each `[[worker]]` name and label. The version is a hash of those lists; `rev N` counts changes.
- **Worker** (`[shared_config] hub_url = "<hub base url>"`, `worker = "<its [[worker]] name>"`): pulls on start and every `poll_interval` (60s), saves the copy beside its state db, reloads on a new version, and reports the applied version in `/status`.
- **Never shared, always local:** slots, platforms, paths, `[[provider]]` blocks, tokens.
- **Where to edit:** only on the hub. `atr config class set|remove`, `atr repos add|rm`, `atr config set repo.<name>.notify_agent <agent>`, or Telegram `/config class set|remove …`, `/config repo add|remove|notify …` (Confirm). A worker refuses with `edit the lists on the hub`.
- **Check:** `atr config shared` (hub: every worker's state; worker: what it applied and cannot follow), `atr worker list` (`config in sync` / `config DRIFT: has <v> (hub <v>)` / `config NOT FOLLOWING`), the hub dashboard (a `Shared lists` line on each machine card; a machine that differs puts the top line on `Needs attention`), `atr doctor`, the dashboard banner, Telegram `/config shared`.
- **Fix drift:** it clears within the worker's poll. If not: `atr config pull` on the worker shows the error; check `hub_url`, `curl <hub_url>/shared-config` (404 = `serve` is off on the hub), and the hub's `allowed_hosts`. `NOT FOLLOWING` = that worker has no `hub_url` or an older atr.
- **In sync but flagged** (`no [[provider]] here for: X`, `no [[repo]] checkout here for: Y`): add that provider or checkout (`atr repos add <owner/repo> --path <dir>`) on the worker; workers do not clone by themselves. A repo that `[hub.allowed_workers]` keeps on other workers is not reported on a worker that set `worker` and is outside the list.

## Not built yet

Worker logs on the hub dashboard: read a worker's log on that machine (`atr logs`). The hub has no push to a worker; a hand-over is still a GitHub label. Workers do not clone a repo the hub adds, and a new shared-config version reaches a worker by its poll, not a push.
