---
name: atr-hub-ops
description: Install, operate and recover atr's hub and workers (rimusz/agent-task-runner hub mode) — add/drain/remove workers, upgrade order, check lane health, fix a stuck cycle, no source reading needed.
---

# atr-hub-ops

For an agent maintaining an installed atr hub and its workers. Full guide: `docs/hub-and-workers.md`; label and outcome rules: `docs/HUB.md`. Developing atr itself is `skills/atr-dev/SKILL.md`; general operation is `skills/atr/SKILL.md`.

## Model

- Hub = one `atr serve --role hub` (or `ATR_ROLE=hub`): claims labelled issues, picks a named worker, writes its label, follows its `/status`. Runs no tasks.
- Worker = `atr serve` (`--role worker` or `both`) on each runner host; own token, own `/status`.
- The ack is a task appearing in the worker's `/status`. No ack within `[hub] ack_timeout` (3m) reassigns the lane once (recording `hub_events` and notifying `notify_agent`) or releases its label and fails it; 3 missed polls fail/move it too.
- Open cycles older than `[hub] cycle_max_age` (6h) close as `expired` and release labels; label changes or new PR head SHAs supersede the open cycle and start a fresh one.
- Hub state is in its SQLite DB; restarting the hub is safe.
- One dashboard: the hub's `/` shows every machine (up/down/draining, last heartbeat, free slots, what it runs), every task grouped Running / Waiting / Held / Stuck / Done today with a plain reason, and provider usage. It is built only from each worker's `/status`. `--role worker` serves no page; a hub's own machine page is `/machine` on that host only.

## Install

1. Worker host: `atr init`, add repos with the worker's labels (`atr:<name>`, `:ios`, `:android`), `atr service install` with service env `ATR_ROLE=worker`, and expose only `/status` on the tailnet: `tailscale serve --bg --https=443 --set-path /status http://127.0.0.1:7420/status` (loopback `listen`). Nothing else has to be reachable from the hub.
2. Hub host: second config (own `state_db`, `listen`), `[hub] enabled = true`, one `[[worker]]` per runner with `status_url` (all remote is fine), `[notify.tincan] enabled = true`. Service env `ATR_ROLE=hub`, `ATR_CONFIG=<hub config>`. Details and plist/unit notes: `docs/hub-and-workers.md#install`.
3. Hub dashboard on the tailnet: `tailscale serve --bg --https=443 http://127.0.0.1:<hub port>` on the hub host, and `[dashboard] public_url` set to that address (Telegram `/ui` sends it).
4. Verify: `atr worker list` (each worker up, auth ok), `atr doctor`, and the hub page: the top line says `All good` and every machine card has a heartbeat a few seconds old.

## Daily commands

```sh
atr worker list [--json]
atr worker add --name <n> --status-url <https url>     # checks /status first
atr worker drain --name <n> | undrain --name <n>
atr worker remove --name <n>
atr hub cycles [--all] [--json]
atr hub reset <repo>#<n>
```

Telegram (owner chats; changes ask Confirm): `/workers`, `/worker add|drain|undrain|remove`, `/hub cycles|reassign <owner/repo> <issue>|reset <owner/repo> <issue>`, `/status` (includes **Other hosts** with each remote worker's active/held/needs-you tasks and links, or `unreachable`), and `/approve <key>` (keeps agent test edits on a `needs_attention` task and re-runs). Alerts are 3–6 line plain-words cards with `Why:` and `Next:` commands (deduped for 6h per task+state; set `[telegram] alerts = "failures"` for fail-only mode and `daily_summary = "04:00 UTC"` for a morning digest).

## Upgrade order

drain every worker → wait until idle (`atr worker list` running 0) → `atr upgrade` on it → undrain → next worker → hub last.

## Diagnose

0. Hub dashboard (`atr ui` on the hub host, or its tailnet address; JSON at `/hub.json`): the top line (`All good` / `Needs attention` / `Down`) lists what is wrong; a `Down` card's **Details** shows why the last `/status` read failed; **Stuck** lists what needs someone. `curl -s http://127.0.0.1:<hub port>/hub.json | jq .overall` gives the same answer to a script.
1. `atr worker list` — down/unreachable/auth fail/draining/slots.
2. `/hub cycles` (Telegram) or `atr hub cycles` — each lane's worker, state, detail (`no ack`, `moved from …`, `worker … unreachable`) and `[route_reason]`.
3. `atr tasks <key>` and `dashboard.json` (`route_reason`, `hub_routing`, `hub_placement`) — inspect the one-line smart-router decision (tier, quota windows checked, host load, or wait reason when all workers are over limits).
4. Lane stuck `assigned`: wait `ack_timeout`, else check the worker's `[[repo]] label`, the GitHub labels exist, and `curl <status_url>`.
   Issue never claimed: `atr status` prints `hub waiting: owner/repo#N — …` with one reason per worker. `GitHub intake off`, `has no [[repo]] for owner/repo` and `does not watch atr:<name> on owner/repo` mean that worker's own poller would never start the task (fix its `[github]` / `[[repo]] label`); `not allowed for owner/repo <class>` is `[hub.allowed_workers]`.
5. Stuck cycle (issue never re-claimed): `atr hub reset <repo>#<n>` or `/hub reset <owner/repo> <issue>`, then re-apply the intake label.
6. Move a running lane: `/hub reassign <owner/repo> <issue>`; the old task keeps running until cancelled on its host.
7. Never copy a worker token to the hub; never edit `hub_lanes` by hand when `/hub reset` does it.
8. A worker answers 404 at `/`: intended in `--role worker`. `curl http://127.0.0.1:7420/status` on that host must still answer; `[dashboard] worker_page = true` gives a local-only page there.
9. No usage bars: the worker's plan meters come from its `/status` (refreshed in the background at most every five minutes); an older worker, `ATR_PLAN_USAGE=off`, or a CLI with no plan meter shows none.

## Keep a repo on named workers

`[hub.allowed_workers]` on the hub, keyed by `[[repo]]` name or GitHub slug (or a class: `coding`, `proof`, `research`), value = worker names. The repo must also be in `[hub] repos` (or `repos` empty). Example: `atr = ["rsmbp"]`, `nixer-app = ["mini", "m1"]`. An issue of a listed repo waits rather than spill onto another worker. `atr worker list` prints `allowed: <repo> -> <workers>` and `allowed: warning: …` for a key or name that cannot work; `atr doctor` warns the same (`hub allowed_workers`). On the hub host the poller ignores hub intake labels of a hub-routed repo. Recipe: `docs/hub-and-workers.md#keep-a-repo-on-named-workers`.

## Smart router

- Built into the hub (`[hub.router]`, on by default when `[hub] enabled = true`; optional `[hub.router.tiers]` overrides): chooses provider, model, and worker from **difficulty tier** (`easy` / `normal` / `hard`), **quota left in every window** (`5h`, `7d` / `weekly`; `unknown` is never skipped), and **host load** (#185 `load_per_core`, free memory, heavy cap).
- **Spark first for easy work:** `easy` / monitoring / `research` tasks promote `spark` (DeepSeek) first within what the class list allows; `hard` / coding keeps the class list order; retries escalate one tier (`easy` -> `normal` -> `hard`).
- **`agy` chain:** `gemini-pro-orchestrator-neon` (Gemini) -> `claude-sonnet-5-5-medium` -> `claude-opus-5-5-medium` -> next provider; no OpenAI models.
- **Strict pins win:** `provider:`/`model:` labels, `--provider`, and `--model` bypass the router and record `strict pin: ... (router bypassed; ...)`.
- Every decision records a one-line reason in `atr tasks <key>`, `atr hub cycles`, `/status`, and `dashboard.json` (`route_reason` and `hub_routing`).

## Not built yet

Worker logs on the hub dashboard and pushed heartbeats (issue #211; the heartbeat is the hub's last `/status` read), and hub-owned shared config push with drift flags (issue #177 scope). Until then keep provider and repo lists identical on each machine by hand, and read a worker's log on that machine (`atr logs`).
