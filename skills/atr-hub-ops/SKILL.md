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

## Install

1. Worker host: `atr init`, add repos with the worker's labels (`atr:<name>`, `:ios`, `:android`), `atr service install`, expose `/status` on the tailnet (Tailscale Serve, loopback `listen`).
2. Hub host: second config (own `state_db`, `listen`), `[hub] enabled = true`, one `[[worker]]` per runner with `status_url` (all remote is fine), `[notify.tincan] enabled = true`. Service env `ATR_ROLE=hub`, `ATR_CONFIG=<hub config>`. Details and plist/unit notes: `docs/hub-and-workers.md#install`.
3. Verify: `atr worker list` (each worker up, auth ok), `atr doctor`.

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

1. `atr worker list` — down/unreachable/auth fail/draining/slots.
2. `/hub cycles` (Telegram) — each lane's worker, state and detail (`no ack`, `moved from …`, `worker … unreachable`).
3. Lane stuck `assigned`: wait `ack_timeout`, else check the worker's `[[repo]] label`, the GitHub labels exist, and `curl <status_url>`.
4. Stuck cycle (issue never re-claimed): `atr hub reset <repo>#<n>` or `/hub reset <owner/repo> <issue>`, then re-apply the intake label.
5. Move a running lane: `/hub reassign <owner/repo> <issue>`; the old task keeps running until cancelled on its host.
6. Never copy a worker token to the hub; never edit `hub_lanes` by hand when `/hub reset` does it.

## Not built yet

One hub dashboard, hub-owned shared config (provider/repo lists) with drift flags, difficulty routing and the Spark tier (issue #177 scope). Until then keep provider and repo lists identical on each machine by hand.
