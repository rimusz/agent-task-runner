# Hub and workers: install, operate, recover

How to run atr's hub and its workers as separate services, and keep them healthy. The label rules, slots, outcomes and end-wake are in [HUB.md](HUB.md); this page is the operator's guide. An agent can follow it (and `skills/atr-hub-ops/SKILL.md`) without reading source.

## Architecture

```mermaid
flowchart LR
  GH[GitHub issues and PRs] -->|intake label| Hub
  Hub -->|one gh issue edit: worker label| GH
  GH -->|worker label| W1[Worker mini]
  GH -->|worker label| W2[Worker m1]
  Hub -->|GET /status| W1
  Hub -->|GET /status| W2
  Hub -->|one end-wake| Tincan
```

- **Hub**: one atr process. Reads intake labels, picks a named worker, writes its label, then follows that worker's `/status`. It has no LLM, runs no tasks and holds no worker token.
- **Worker**: an atr process that runs tasks. Watches only its own labels (`atr:<name>`, `:ios`, `:android`) with its own GitHub token. Serves `/status` for the hub.
- **Single host (default)**: one `atr serve` is both (`--role both`). Nothing to change; it behaves as before.
- **Split**: run the hub as its own service with `atr serve --role hub` (no scheduler, no GitHub polling of its own, no task runner), and each worker with `--role worker` (or the default `both`). A hub fix or restart then never waits for a runner to go idle.

### Assignment, ack, reassign

1. The hub claims an issue and records one lane row per lane in its database (`hub_lanes`), then writes the worker label (one edit).
2. The **ack** is the worker showing a task for that lane in its `/status`. The hub waits `[hub] ack_timeout` (default `3m`, `0` = off).
3. No task in time: the lane times out with `no ack`, and the hub **reassigns** it to the next eligible worker (swaps the label, records `ack_timeout_reassigned` in `hub_events`, and notifies the repo's `notify_agent`). If no worker can take it (or it was already moved once), the hub **releases** the worker label, fails the lane (`ack_timeout_released`), removes any kept class label, and sends an urgent end-wake.
4. Open cycle max age: any open cycle older than `[hub] cycle_max_age` (default `6h`, `0` = off) closes as `expired`, removes stale labels, records `cycle_expired`, and sends an urgent end-wake.
5. Label changes (e.g. re-labelling `atr:test` or adding `atr:<worker>:<lane>`) and new PR head SHAs supersede the open cycle (`cycle_superseded`) and start a fresh one.
6. Worker down: 3 polls in a row without `/status` fail the lane (moved if another worker is healthy).
7. Hub restart: lane rows, wakes, notes and events are in SQLite, so a restart resumes following in-flight lanes and never repeats a wake.

## Install

Both services run on the same binary. Use separate config files and ports for hub and worker on one host (they cannot share a `state_db` or a `listen` address).

### Worker (every host that runs tasks)

```sh
atr init                      # config, GitHub token on this host (tokens never leave it)
atr repos add rimusz/<repo> --path ~/<checkout> --label atr:<name>,atr:<name>:ios,atr:<name>:android
atr service install           # launchd (macOS) or systemd --user (Linux): `atr serve`
tailscale serve --bg --https=443 http://127.0.0.1:7420   # /status on the tailnet, see REMOTE-ACCESS.md
```

Keep `listen` on loopback. The hub reads `https://<host>.<tailnet>.ts.net/status`.

### Hub

On the always-on host, a second config (`~/.config/atr/hub.toml`) with its own `state_db`, `listen` (for example `127.0.0.1:7421`), `[hub]` and one `[[worker]]` per runner. On the same Mini the worker service is a normal remote worker reached by its loopback or tailnet `/status`:

```toml
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
proof_class_label = "atr:test"
coding_class_label = "atr:code"
ack_timeout = "3m"
notify_agent = "nixer"

[[worker]]
name = "mini"
status_url = "http://127.0.0.1:7420/status"   # the worker service on this host

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
```

A hub with only remote workers is valid (no `local = true` needed). `[notify.tincan] enabled = true` is required for the end-wake.

launchd: copy `contrib/dev.atr.serve.plist` to `~/Library/LaunchAgents/dev.atr.hub.plist`, change `Label` to `dev.atr.hub`, set `ATR_CONFIG` to the hub config and add `ATR_ROLE` = `hub` in `EnvironmentVariables` (the wrapper passes the env to `atr serve`). On the worker service set `ATR_ROLE` = `worker` the same way. Then `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.atr.hub.plist`.

systemd: a second user unit with `Environment=ATR_ROLE=hub`, `Environment=ATR_CONFIG=%h/.config/atr/hub.toml` and `ExecStart=<atr> serve`.

## Config keys

| Key | Default | Meaning |
|---|---|---|
| `[hub] ack_timeout` | `3m` | An unclaimed lane must show a task within this; else it is reassigned or released. `0` = off. |
| `[hub] cycle_max_age` | `6h` | Open cycles older than this close as `expired` and release labels. `0` = off. |
| `[hub] poll_interval` / `status_poll_interval` | `60s` / `2m` | Intake poll and worker `/status` poll. The ack is checked at the status poll, so the effective wait is `ack_timeout` rounded up to the next poll. |
| `[hub] retry_once` | `true` | One retry (local) or move (remote) per lane. |
| `[[worker]] drain` | `false` | No new lanes; in-flight lanes still finish. |
| `atr serve --role` / `ATR_ROLE` | `both` | `hub`, `worker` or `both`. |

Everything else: [CONFIG.md](CONFIG.md#hub-mode-hub-and-worker).

## Operate

```sh
atr worker list                 # live check: up/down, [draining], slots, auth
atr worker add --name m1 --status-url https://m1.example.ts.net/status
atr worker drain --name m1      # no new lanes; in-flight lanes finish
atr worker undrain --name m1
atr worker remove --name m1     # entry only; host, token and tasks untouched
atr hub cycles [--all] [--json] # list open (or all) hub cycles
atr hub reset <repo>#<n>        # close a cycle and drop its rows
```

Each edit keeps comments, writes `config.toml.bak` and SIGHUPs the hub.

### Telegram (same actions, owner chats only)

| Command | Does | Confirm |
|---|---|---|
| `/workers` | `atr worker list` view | no |
| `/worker add <name> <status_url>` | check `/status`, then add | yes |
| `/worker drain <name>` / `undrain <name>` | drain or resume | yes |
| `/worker remove <name>` | delete the entry | yes |
| `/hub` (or `/hosts`) | hub and worker overview | no |
| `/status` | today's local tasks plus **Other hosts** (remote workers' running/waiting/held/needs-you tasks with links, or `unreachable`) | no |
| `/approve <key>` | keep agent test edits on a `needs_attention` task and re-run (`protect_tests` off for that task) | yes |
| `/hub cycles` | lanes the hub follows, with worker, state and detail | no |
| `/hub reassign <owner/repo> <issue>` | move the issue's still-assigned remote lanes to another worker on the next poll | yes |
| `/hub reset <owner/repo> <issue>` | drop the hub's rows for the issue (labels stay; re-apply an intake label to restart) | yes |

### Upgrade order

1. `atr worker drain --name <w>` for each worker (or `/worker drain`).
2. Wait until `atr worker list` shows it idle (running 0).
3. `atr upgrade` on the worker host, then `atr worker undrain`.
4. Repeat for the next worker; upgrade the **hub last** (`atr upgrade` on the hub host). A hub restart is safe at any time: lanes persist.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Lane stays `assigned`, no task on the worker | Worker never saw the label. Wait for `ack_timeout`: the hub moves it. Else check the worker's `[[repo]] label` lists `atr:<name>,atr:<name>:ios,atr:<name>:android`, the label exists on GitHub, and `atr worker list` shows it reachable. |
| Lane keeps moving between workers | Both fail the ack: label missing in the repo or both workers' pollers are off. `/hub cycles` shows `no ack`. |
| "worker unreachable" final fail | `/status` was down for 3 polls and no other worker was healthy. Fix the worker (tailscale serve, service up), then re-apply the intake label. |
| Stuck cycle (issue never claims again) | Normally superseded automatically by label/`head_sha` changes or closed after `cycle_max_age`. To close immediately: `atr hub reset <owner/repo>#<n>` or Telegram `/hub reset <owner/repo> <issue>`, then re-apply the intake label. |
| Missing heartbeat | The hub reads `/status` over HTTP every `status_poll_interval`; there is no push channel. `curl <status_url>` from the hub host; 403 `host header denied` means the name is not in the worker's `allowed_hosts`. |
| Reassign did nothing | Only lanes the hub claimed (not observed ones) and not on the local worker move; `/hub reassign` replies "no assigned lane". |
| Drained worker still shows tasks | Intended: drain stops new lanes only. Cancel tasks on that host if you must stop them. |
| No end-wake | `[notify.tincan] enabled = true` is required; `atr doctor`. |

## Hub database tables

SQLite `state_db` of the hub process:

| Table | Holds |
|---|---|
| `hub_lanes` | one row per `(repo, issue, lane)`: worker, label, state (`assigned`/`passed`/`failed`/`expired`), `tries`, `misses`, task key, detail, `created` (claim time, reset on a move; the ack deadline starts here), `head_sha`, `labels_sig` |
| `hub_wakes` | the one end-wake per issue: verdict, state (`pending`/`sent`/`gave_up`), attempts |
| `hub_notes` | one-shot dedupe markers (class-label release, multi-class comment) |
| `hub_events` | lifecycle audit log (`ack_timeout_reassigned`, `ack_timeout_released`, `cycle_expired`, `cycle_superseded`, `cycle_reset`, `lane_moved`, `lane_reassigned`) |

## Not built yet

Tracked in issue #177 and its scope comments: one hub dashboard for all workers (health cards, task groups, usage bars) replacing the per-machine pages; a hub-owned shared config (provider lists, repo list) pushed to workers with drift flags; difficulty-based provider routing with a Spark (DeepSeek) first tier; `/config` in Telegram for those lists. Today each machine keeps its own dashboard and its own provider/repo lists; keep them identical by hand.
