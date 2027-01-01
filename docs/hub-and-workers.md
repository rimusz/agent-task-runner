# Hub and workers: install, operate, recover

How to run atr's hub and its workers as separate services, and keep them healthy. The label rules, slots, outcomes and end-wake are in [HUB.md](HUB.md); this page is the operator's guide. An agent can follow it (and `skills/atr-hub-ops/SKILL.md`) without reading source.

## Architecture

```mermaid
flowchart LR
  GH[GitHub issues and PRs] -->|intake label| Hub
  Hub -->|one gh issue edit: worker label| GH
  GH -->|worker label| W1[Worker mhost]
  GH -->|worker label| W2[Worker m1]
  Hub -->|GET /status| W1
  Hub -->|GET /status| W2
  W1 -->|POST /hub/report| Hub
  W2 -->|POST /hub/report| Hub
  W1 -.->|GET /shared-config, opt-in| Hub
  W2 -.->|GET /shared-config, opt-in| Hub
  Hub -->|one end-wake| Tincan
  You[You, on the tailnet] -->|one dashboard| Hub
```

- **Hub**: one atr process. Reads intake labels, picks a named worker, writes its label, then follows that worker's `/status`. It has no LLM, runs no tasks and holds no worker token. It can also own the provider class lists and the repo list for every machine ([Shared config](#shared-config)).
- **Worker**: an atr process that runs tasks. Watches only its own labels (`atr:<name>`, `:ios`, `:android`) with its own GitHub token. Serves `/status` for the hub, and with `[hub_report]` pushes task reports (queued, started, finished, failed) and a heartbeat to it.
- **Single host**: the same two services on one machine. `atr service install` sets up the hub (`dev.atr.hub` / `atr-hub.service`) and the worker (`dev.atr.serve` / `atr.service`) there too; the hub reaches its worker on loopback. One process that is both is `atr service install --role both`, or `atr serve` run by hand (default `--role both`).
- **One dashboard**: the hub's page shows every machine, every task and provider usage, built from the same `/status` reads. A worker keeps only a small page of its own, for someone at that machine ([HUB.md](HUB.md#the-workers-own-page)). See [Hub dashboard](#hub-dashboard).
- **Why two services**: the hub runs as `atr serve --role hub` (no scheduler, no GitHub polling of its own, no task runner) and each worker as `--role worker`. A hub fix or restart then never waits for a runner to go idle.

### Assignment, ack, reassign

1. The hub claims an issue and records one lane row per lane in its database (`hub_lanes`), then writes the worker label (one edit).
2. The **ack** is the worker showing a task for that lane in its `/status`. The hub waits `[hub] ack_timeout` (default `3m`, `0` = off). A worker with `[hub_report]` reports the new task at once, so the hub reads its `/status` within seconds instead of at the next poll.
3. No task in time: the lane times out with `no ack`, and the hub **reassigns** it to the next eligible worker (swaps the label, records `ack_timeout_reassigned` in `hub_events`, and notifies the repo's `notify_agent`). If no worker can take it (or it was already moved once), the hub **releases** the worker label, fails the lane (`ack_timeout_released`), removes any kept class label, and sends an urgent end-wake.
   A proof lane (`ios`, `android`, or a whole-issue `atr:test` lane) passes only when its agent ends with `VERDICT: PASS` (#362). `NOT PROVEN`, `FLAKY` or no verdict line ends it `not_proven`, `FAIL` ends it `failed`; neither is retried or moved, and the cycle ends `not_proven` (urgent end-wake naming the lane) or `failed`. A worker older than #362 shows no verdict, so its proof lanes end `not_proven`: bring it to the hub's version.
   A worker that already has the lane's task from a run that started before the assignment is never left (#363): only a run that starts after the hand-over counts (`/status` `tasks[].run_started_at`), and a re-label does not run a task again, so moving it would re-run it on another host. While that task is live the lane waits on that worker; once it rests (passed or not) the lane ends `failed` there with `not run in this cycle: …` (`ack_prior_outcome`, log `hub: unacked lane not reassigned: …`). To run it again, comment on the issue or `atr retry <key>` on that worker. The reassign log line says why: `reason="no ack: <worker> showed no start, finish or fail for this lane within <limit>s (waited <n>s)"`.
4. Open cycle max age: any open cycle older than `[hub] cycle_max_age` (default `6h`, `0` = off) closes as `expired`, removes stale labels, records `cycle_expired`, and sends an urgent end-wake.
5. Label changes (e.g. re-labelling `atr:test` or adding `atr:<worker>:<lane>`) and new PR head SHAs supersede the open cycle (`cycle_superseded`) and start a fresh one.
6. Worker down: 3 polls in a row without `/status` fail the lane (moved if another worker is healthy).
7. Issue or pull request merged or closed on GitHub: the hub stops working on it. It asks GitHub once per open cycle on every `status_poll_interval` poll, and again right before a retry, move, reassign, expiry or end-wake. A merged or closed issue's cycle is dropped (`issue_closed` in `hub_events`, with `merged` or `closed`) with no wake, no notify and no label edit, and a task still sitting on a worker for it is not adopted. Details: [HUB.md](HUB.md#merged-and-closed-issues).
8. Hub restart: lane rows, wakes, notes, events and worker heartbeats are in SQLite. On start the hub logs `hub: started; resuming in-flight lanes from the state db: …` and runs an outcome pass at once, so it goes on following every open lane on the same worker with the same task. A task that finished while the hub was down is read on that first pass, the end-wake goes out once, and nothing is claimed twice. Miss counts and the ack clock carry over. A worker that could not deliver a report keeps it and sends it when the hub answers again.

## Install

Both services run on the same binary and are installed by one command:

| `atr service install …` | Installs | Use on |
|---|---|---|
| (no `--role`) | the hub and the worker. A host with no `hub.toml` is moved to the pair first, with a backup ([runbook](runbooks/HUB-MIGRATION.md)) | the hub's host, and any single host |
| `--role worker` | only the worker, `ATR_ROLE=worker` | a host whose hub is on another machine. A bare install picks this by itself when `[hub_report] hub_url` points at another machine |
| `--role hub` | only the hub, on the `hub.toml` beside the config | the hub's host, to rewrite just the hub service |
| `--role both` | one process that is hub and worker | a host that should stay as it was before v0.1.76 |

`--dry-run` prints what would be written and changes nothing. The hub's config is always `hub.toml` beside the worker's `config.toml`; the two never share a `state_db`, a state folder or a `listen` address. Install refuses while the worker has running, queued or open-session work, because it restarts it (`--force` interrupts it).

### Worker (every host that runs tasks)

```sh
atr init                      # config, GitHub token on this host (tokens never leave it)
atr repos add rimusz/<repo> --path ~/<checkout> --label atr:<name>,atr:<name>:ios,atr:<name>:android
atr service install --role worker   # launchd (macOS) or systemd --user (Linux), ATR_ROLE=worker
# Only /status goes on the tailnet. Nothing else on port 7420 is reachable from other machines.
tailscale serve --bg --https=443 --set-path /status http://127.0.0.1:7420/status
```

Keep `listen` on loopback. The hub reads `https://<host>.<tailnet>.ts.net/status`. That one path is all the hub needs: assignment, the ack, outcomes and the hub dashboard all come from it. `--role worker` writes `ATR_ROLE` = `worker` into the service, so the machine serves no dashboard on the tailnet: only the worker's own small page, at `http://127.0.0.1:7420/` on the machine itself. What each role serves is in [Who serves what](#who-serves-what).

A worker that already runs `tailscale serve --bg --https=443 http://127.0.0.1:7420` (the whole port) keeps working. To narrow it: `tailscale serve --https=443 off`, then the `--set-path /status` command above, then `tailscale serve status` (it must list `/status` only) and `atr worker list` on the hub.

To push task reports and a heartbeat to the hub, add to the worker's config (then `atr service restart`, or SIGHUP):

```toml
[hub_report]
hub_url = "https://<hub-host>.<tailnet>.ts.net"   # the hub's listener; on the hub's own host: http://127.0.0.1:7421
worker = "<name>"                                 # this host's [[worker]] name in the hub's config
```

`hub_url` is the hub's listener as this worker reaches it: for a worker on another host, the tailnet address of the hub dashboard (see [Hub](#hub) below). Without `[hub_report]` the hub still follows the worker by polling `/status`.

### Hub

On the always-on host, run `atr service install`. With no `hub.toml` yet it writes `~/.config/atr/hub.toml` from `config.toml` (its own `listen`, for example `127.0.0.1:7421`, its own state folder, `[hub]`, and this host's worker as a `[[worker]]`), turns the hub off in `config.toml`, and installs both services, the worker first. What it writes, the backup, the stored pause and the undo (`atr service unsplit`) are in the [runbook](runbooks/HUB-MIGRATION.md). A hub on a host that never ran one starts paused: `ATR_CONFIG=~/.config/atr/hub.toml atr resume` starts it claiming.

Then edit the hub tables in `hub.toml` (or `ATR_CONFIG=~/.config/atr/hub.toml atr worker add …`). On the hub's own host the worker service is a normal remote worker reached by its loopback or tailnet `/status`:

```toml
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
proof_class_label = "atr:test"
coding_class_label = "atr:code"
ack_timeout = "3m"
notify_agent = "app-team"

[[worker]]
name = "mhost"
status_url = "http://127.0.0.1:7420/status"   # the worker service on this host

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
```

A hub with only remote workers is valid (no `local = true` needed). `[notify.tincan] enabled = true` is required for the end-wake.

Put the hub's port on the tailnet to open the dashboard from a phone or another Mac: `tailscale serve --bg --https=443 http://127.0.0.1:7421` on the hub host (when the worker service on the same host already uses 443, give the hub another port: `--https=8443`). The dashboard is then `https://<hub-host>.<tailnet>.ts.net/`. Set `[dashboard] public_url` to that address in `hub.toml` so Telegram `/ui` sends it: the bot runs in the worker, and on a host with a hub service it reads the link from the `hub.toml` beside its own config (the worker's own `public_url` is used only when `hub.toml` has none). A worker on another machine has no `hub.toml`; there the key goes in its own `config.toml`.

What `atr service install` writes (do not copy plists by hand):

| | Worker | Hub |
|---|---|---|
| launchd | `~/Library/LaunchAgents/dev.atr.serve.plist`, label `dev.atr.serve` | `~/Library/LaunchAgents/dev.atr.hub.plist`, label `dev.atr.hub` |
| systemd | `~/.config/systemd/user/atr.service` | `~/.config/systemd/user/atr-hub.service` |
| `ATR_ROLE` | `worker` | `hub` |
| `ATR_CONFIG` | `~/.config/atr/config.toml` | `~/.config/atr/hub.toml` |
| boot errors (macOS) | `~/Library/Logs/atr.boot.err` | `~/Library/Logs/atr.hub.boot.err` |
| older part of that file, kept at each 1 MiB cut | `atr.boot.err.1` | `atr.hub.boot.err.1` |
| launchd `ExitTimeOut` / `ThrottleInterval` | `60` / `10` | `60` / `10` |

The last row is how long launchd lets a stopping service take before it kills it, and how fast it starts one again that keeps exiting ([CONFIG.md](CONFIG.md#service-stop-and-restart-times-macos)). A plist from an older atr has neither key: `atr doctor` warns (`launchd keys`), and `atr service install` writes them.

`atr doctor` prints one `services` line with what is installed and in which role. On a Mac without a screen: [Headless Mac over SSH](runbooks/HUB-MIGRATION.md#headless-mac-over-ssh).

## Config keys

| Key | Default | Meaning |
|---|---|---|
| `[hub] ack_timeout` | `3m` | An unclaimed lane must show a task within this; else it is reassigned or released. `0` = off. |
| `[hub] cycle_max_age` | `6h` | Open cycles older than this close as `expired` and release labels. `0` = off. |
| `[hub] poll_interval` / `status_poll_interval` | `60s` / `2m` | Intake poll and worker `/status` poll. The ack is checked at the status poll, so the effective wait is `ack_timeout` rounded up to the next poll. |
| `[hub] retry_once` | `true` | One retry (local) or move (remote) per lane. |
| `[hub.router] enabled` | follows `[hub] enabled` | Smart router (difficulty tiers, multi-window quota, host load). |
| `[hub.router] spark_provider` | `"spark"` | Free Spark DeepSeek provider promoted first for `easy` / monitoring tasks. |
| `[hub.router] quota_threshold` | `0.90` | Fallback per-window quota skip threshold (`0..=1`) when a provider does not set `skip_at`. |
| `[hub.router.tiers]` | `easy = ["spark"]` | Optional `easy` / `normal` / `hard` preferred provider lists (reorders only within the class list). |
| `[[worker]] drain` / `hold` | `false` | No new lanes; in-flight lanes still finish. `hold` is the operator hold from `atr worker drain` or `/drain`. A `daytime_only` window and `weekends = false` do not clear it. |
| `[[worker]] aliases` | empty | Extra names for drain and undrain (`macbook`). |
| `[[worker]] timezone` | empty | IANA zone for `window`. Empty uses `display_timezone`. |
| `[[worker]] weekends` | `true` | `false`: no new lanes on Saturday and Sunday (UTC). |
| `[hub_report] hub_url` (on a worker) | empty (off) | Base URL of the hub's listener. Set it and the worker pushes task reports and a heartbeat to `<hub_url>/hub/report`. |
| `[hub_report] worker` (on a worker) | none | This host's `[[worker]]` name on the hub. Required with `hub_url`. |
| `[hub_report] heartbeat_interval` (on a worker) | `30s` | Time between heartbeats, 5s to 10m. A task report goes out within about 2 seconds whatever this is. |
| `[hub] command_token_file` (on the hub) | empty (off) | File with the key a worker's chat bot sends to `POST /hub/command` for `/drain`, `/undrain`, `/hosts` and `/hub cycles`, `/hub reassign`, `/hub reset`. Empty: that route answers 503. See [Drain and undrain from chat on a split host](#drain-and-undrain-from-chat-on-a-split-host). |
| `[hub_report] command_token_file` (on the worker that runs the bot) | empty (off) | File with the same key. Set it and the bot sends `/drain`, `/undrain`, `/hosts` and `/hub cycles`, `/hub reassign`, `/hub reset` to `<hub_url>/hub/command` instead of answering from its own process. |
| `[telegram] enabled`, `[slack] enabled` (in `hub.toml`) | `false` | The hub service runs the chat bot. Turn it off in `config.toml` at the same time (`atr service move-bot hub` does both): one bot token has one receiver. See [The chat bot in the hub service](#the-chat-bot-in-the-hub-service). Task commands from it go to the workers with `[hub] command_token_file` / `[hub_report] command_token_file` ([Task commands through the hub](#task-commands-through-the-hub)). |
| `[dashboard] worker_page` | `false` | `--role worker` only: keep this machine's full page at `/machine`, answered on the machine itself only. The worker's own small page at `/` needs no setting. |
| `atr serve --role` / `ATR_ROLE` | `both` | `hub`, `worker` or `both`. |
| `atr serve --import-history` | off | Hub, one start only: adopt the tasks the workers already show, and wake for them, instead of recording them as history. See [HUB.md](HUB.md#first-start-on-a-new-state-db). |

Everything else: [CONFIG.md](CONFIG.md#hub-mode-hub-and-worker).

### Trust model: one shared key

The hub and its workers share **one** key: the same file content in `[hub] command_token_file` on the hub and in `[hub_report] command_token_file` on every worker. There is no per-worker key and no scope. Treat every host that holds it as fully trusted, the same as the hub (#555).

What the key lets its holder do:

| Where | Route | With the key |
|---|---|---|
| hub | `POST /hub/command` | drain or undrain any worker (with `--cancel`, cancel its tasks), `/hub reassign` and `/hub reset` any cycle, read `/hosts` and `/hub cycles` |
| hub | `POST /hub/report` | send a report as **any** `[[worker]]` name: the key is not tied to a worker, so a keyed report for another name is taken as that worker's (its chat buttons are kept, watch incidents and the stuck clock count it) |
| every worker | `POST /worker/chat` | run any task command there (`/add`, `/code`, `/test`, `/task`, `/diff`, `/steer`, `/cancel`, `/retry`, `/approve`, `/pr`), the listings (`/tasks`, `/usage`, `/shadow`, `/repos`, `/providers`, `/doctor`, `/tokens`, `/diag`), provider switches (`/enable`, `/disable`, and `/providers` add, enable, disable, move or model), chat with its assistant, and tap its buttons |
| every worker | `POST /worker/task` | queue any same-branch coding task on a repo and branch that worker has; `title`, `body` and `labels` come from the caller (per-PR watch uses this route for a fix) |

So whoever reads one worker's key file (or takes over that host) can command the hub and every other worker. A worker cannot tell the hub from another worker, and the hub cannot tell which worker sent a keyed request.

What still holds:

- The key only travels over `https://` or to loopback (`http://127.0.0.1`, `localhost`, `[::1]`). The worker sends it on a report only when that check passes, and the hub's sends to a worker do the same, so atr does not send the key anywhere else and never logs or shows it. A plain-http `hub_url` to a host that is not loopback withholds the key, and the worker does not act on what that hub answers, since anyone on the path could change it. The worker still sends the report and the hub still places work on it, but without `[hub_report] trust_plain_http = true` it ignores the reply's `cancel` list (a chat `/drain <worker> --cancel` cancels nothing there), its `drain` word, and the upgrade slot and hold, so `[upgrade] follow_hub` stays off (`on, but [hub_report] hub_url is plain http to another host`). It logs one warning, and `atr doctor` warns with `hub report transport`. Delivery state is still applied on purpose: the hub's "stored" answers for held task cards and its chat alert and reply flags, so the worker does not send a card twice or hold back newer ones; someone on the path can drop or fake those, and only `https://` protects them. Set `trust_plain_http = true` only on a network that already encrypts and authenticates traffic between hosts ([CONFIG.md](CONFIG.md#hub-mode-hub-and-worker)).
- The hub reads each worker's `/status` without following redirects (a 3xx is a failed read), as its keyed sends to a worker already did, so a redirect cannot point that read at another host. It warns at start and in `atr doctor` (`hub worker <name> transport`) about a `status_url` that is plain http to another host, and still reads it.
- A missing or wrong key on `POST /hub/command`, `POST /worker/chat` and `POST /worker/task` is answered 401 from the headers, before the body is read, and logged on the receiving side as `http: refused a request` with the route and the reason (`missing key` or `invalid key`; never the key). A foreign `Origin` (403) and a body over the route's size cap (413) are logged the same way ([REMOTE-ACCESS.md](REMOTE-ACCESS.md)). A wrong key on `POST /hub/report` is not a 401. The hub logs `hub: a report came with a key that is not [hub] command_token_file; taken as one without a key` and takes the report as one without a key. A report with no key is the same outcome, and that case logs nothing.
- With or without `[hub] command_token_file` set on the hub, a report without the key is still taken from any host that can reach the hub, as the `[[worker]]` it names. It updates that worker's heartbeat and, when it carries a task event, a boot, a stored card, or a prompt or login alert, makes the hub read that worker's `/status` now. It can queue that worker's task cards (only a task card's own buttons; chat buttons need the key) and its needs_attention lines. It can clear that worker's pending hub cancels: keys the report lists as cancelled, and tasks it reports finished or failed, are dropped, and the reply still names what is left to cancel. It can be given the upgrade slot. It never decides a lane: outcomes come from the worker's `/status`. A watch auto-retry runs only for a failure that came with the key, and a report without the key does not change the text or outcome of a failure that came with the key, move the stuck clock, or say that the worker runs watch itself.

Keep it that way:

- Run the hub and all its workers under the same owner, and give the key file mode `0600`, outside any repo. atr does not check that mode.
- Limit who can reach the routes: on a tailnet, an ACL that lets only the workers reach the hub's port and only the hub reach the workers' `/worker/*` (Tailscale Serve can publish just `/status` and `/worker/` paths).
- To rotate it, write the new key into the same file on the hub and on every worker. Each request reads that file, so the new key is used on the next request. A restart or SIGHUP is needed only when the path in the config changes; saving that config file reloads it within a few seconds too. Until a host has the new key, `POST /hub/command`, `POST /worker/chat` and `POST /worker/task` are refused (401), and its reports are taken as reports without a key: they can still queue task cards and needs_attention lines, clear pending cancels and be given the upgrade slot.
- A host you do not trust as much as the hub should not hold the key: leave `[hub_report] command_token_file` empty there. It still reports and gets work; task commands, the assistant and per-PR watch fixes through the hub then do not reach it.

Per-worker or scoped keys are not built (see [Not built yet](#not-built-yet)).

## Reports, heartbeats and what is still polled

| Direction | How | When |
|---|---|---|
| worker to hub: a task was queued, started, finished or failed | push, `POST /hub/report` | within about 2 seconds |
| worker to hub: heartbeat (running tasks, slots, version) | push, same route | every `[hub_report] heartbeat_interval` (30s) |
| worker to hub: task alert cards, when the hub's chat bot sends them | push, same route (`alerts`) | with the next report, until the hub stored them (see [The chat bot in the hub service](#the-chat-bot-in-the-hub-service)) |
| worker to hub: the reply to the chat that started a task, when the hub's bot sends those | push, same route (`alerts` with `reply_to`) | at once (a held reply wakes the report loop, #540), then with every report until the hub stored it (see [Task commands through the hub](#task-commands-through-the-hub)) |
| worker to hub: macOS human prompts and daily CLI login health (opt-in `[prompt_alert]`) | push, same route (`prompt_state`, `login_health`) | when changed and on heartbeats; only the hub notifies (`human_prompt`, `login_health` events; see [HUB.md](HUB.md#human-prompts-and-cli-login-health)) |
| hub to worker: a task command from the hub's chat bot | `POST <worker>/worker/chat`, with the key | when the command arrives |
| hub to worker: outcomes | `GET /status` | at once after a task report, and every `[hub] status_poll_interval` (2m) as the safety net |
| hub to worker: hand-over | a GitHub label | the worker's own poller, every `[github] poll_interval` |
| hub: intake | GitHub poll | every `[hub] poll_interval` (60s) |

So a **worker-only host still polls GitHub** for its own labels (`atr:<name>`, `:ios`, `:android`) on its `[[repo]]` list, with its own token. That is how a task starts and how follow-up comments arrive. It never polls intake labels and never polls the hub. A report only makes the hub read `/status` sooner: the verdict always comes from `/status`. Details: [HUB.md](HUB.md#worker-reports-and-heartbeats).

`atr worker list` on the hub shows each worker's memory (`13.1 of 48 GB available (27%)`, or `13.1 GB available` from a worker that does not report its RAM), atr release (with `(behind the hub)` or `(ahead of the hub)` when it is not the hub's), heartbeat age and last report:

```
m1         atr:m1       remote ios+android [up, running 1, auth ok, 13.1 of 48 GB available (27%), atr 0.1.80 (behind the hub)] · heartbeat 12s ago, last report start app-repo-12-ios 40s ago
```

`heartbeat LATE 9m ago` means three intervals were missed (at least 90 seconds). `no heartbeat yet` means that worker has never reported (no `[hub_report]`, an older atr, or the hub URL is wrong on it).

## Review a pull request with `atr:review`

Off until the hub sets it (#356). Rules: [HUB.md](HUB.md#review-lanes).

1. GitHub repo: create `atr:review` and, per worker that may review, `atr:<name>:review-cli` and `atr:<name>:review-agy`.
2. Hub (`hub.toml`): add `atr:review` to `[hub] intake_labels` and set `review_labels = ["atr:review"]`. Optional: `review_class_label`, and `[hub.allowed_workers] review = ["mhost"]`.
3. Each reviewing worker (`config.toml`): add `atr:<name>:review-cli,atr:<name>:review-agy` to the repo's `[[repo]] label`, and pick each lane's agent:

   ```
   [labels."atr:review-cli"]
   providers = ["grok"]
   strict = true

   [labels."atr:review-agy"]
   providers = ["agy"]
   strict = true
   ```

4. Optional, on the hub: send the end-wake to the agent of whoever opened the pull request:

   ```toml
   [hub.author_agents]
   "my-bot" = "codex-win"
   ```

   Run `atr doctor` on the hub: `hub commit statuses <owner/repo>` must be `ok` (the hub's token needs Commit statuses: Read and write).
5. Label a pull request `atr:review`. `atr hub cycles` on the hub shows the two lanes; each worker shows `<repo>-<n>-review-cli` / `-review-agy`; the pull request gets one `atr review (cli) <sha>: …` and one `atr review (agy) <sha>: …` comment.

## Keep a repo on named workers

Example: all code work on the atr repo runs on the MacBook (`rhost`), and the
the other workers stay free for the app repo.

On the hub:

```toml
[hub]
repos = ["app-repo", "atr"]        # [[repo]] names; a repo not listed here is not hub-routed

[hub.allowed_workers]
atr = ["rhost"]                     # [[repo]] name or GitHub slug
app-repo = ["mhost", "m1"]
```

On each worker, the `[[repo]] label` of a repo it should work on lists that
worker's own labels (`atr:rhost` for coding; add `atr:<name>:ios,atr:<name>:android`
for proof lanes), and GitHub intake is on. A worker that should not work on a
repo simply has no `[[repo]]` for it, or no worker label on it. The worker
never watches an intake label, so polling its own label does not bypass the
hub.

Then check:

```sh
atr doctor            # no `hub allowed_workers` or `hub repo …` warning
atr worker list       # allowed: rimusz/agent-task-runner -> rhost
atr status            # hub workers: host-a free load 0.20/0.85 per core, 13.1 of 48 GB available (27%)  /  hub waiting: owner/repo#N — <reason per worker>
                      # hub versions: all hosts on 0.1.82  (or: 1 host not on 0.1.82: host-b atr 0.1.81 (behind the hub))
atr hub cycles        # which worker each lane is on
```

`atr status` reads the `hub workers:`, `hub waiting:` and `hub versions:` lines from the running hub (they exist only in its memory). If the hub service is stopped it prints `hub workers: unknown (atr serve does not answer on <listen>: …)` and `hub versions: unknown (…)` instead; a running hub on an older atr that does not send the release summary gives `hub versions: unknown (the running hub does not send them; it runs an older atr)`.

What the hub enforces (details in [HUB.md](HUB.md#which-worker-can-take-a-repo)):

- an issue of a listed repo is assigned, reassigned and moved only to workers in its list; with none available it waits, it does not spill over;
- a worker whose `/status` shows GitHub intake off, no `[[repo]]` for that GitHub repo, or a label list without its hand-over label is never chosen, with or without a list;
- on the hub host, the poller ignores hub intake labels on a hub-routed repo, so a leftover `label = "atr:code"` cannot start the task there;
- the hub and a worker may use different `[[repo]] name`s for the same GitHub repo.

## Hub dashboard

One read-only page for the whole swarm, served by the hub at `/` on its own port (`atr ui` on the hub host, or the hub's Tailscale Serve address). `atr ui` reads `hub.toml` beside the config for that port, so it needs no `ATR_CONFIG`; on a worker-only host it opens the worker's own small page and prints the hub's address from `[hub_report] hub_url`. It updates in place every 10 seconds from `/hub.json`, pausing while the tab is hidden (`visibilitychange`) and refreshing once when it becomes visible again; Pause refresh cancels the timer and any queued refresh until you press Resume refresh. It follows the device's light or dark setting (Theme cycles auto, light and dark), and reads well on a phone. Work has tabs, machine, provider and repo filters, a search box (every word you type must appear in the row's machine, task, title, provider or model, repo, class, reason or note) and sortable columns: click a header, or focus it and press Enter or Space; a second click reverses the order and a third returns to the hub's order, stuck first. The time column sorts by the real time, not its text. Choosing a headline problem clears the search and the filters. These controls only change the view. A refresh keeps the focused control and the scroll position, and a long Work list scrolls inside its box. The page keeps a hidden status line for a screen reader. It is updated, and so announced, when the headline or the summary text changes, not on every refresh. When the hub cannot be reached the line says Down.

![Hub dashboard: a "Needs attention" top line, one card per machine, tasks grouped by state with reasons, and provider usage bars](images/hub-dashboard.png)

| Phone, dark | All good |
|---|---|
| ![The same page on a phone in dark mode](images/hub-dashboard-phone.png) | ![Top of the page when everything is fine](images/hub-dashboard-ok.png) |

The screenshots use sample data.

What is on it, top to bottom:

1. **Is everything OK?** One of three answers in plain words, with a one-line count and the list of what is wrong:
   - **All good**: every machine that should be up answers and can be given work, nothing is stuck, and every waiting issue only waits for room.
   - **Needs attention**: a machine is not answering, GitHub sign-in fails on a machine, a machine is `Limited` (the hub cannot hand it work), an issue cannot be taken by any machine, a machine's shared lists differ from the hub's, a task is stuck, or new work is paused on the hub. The one-line count names the first two when there are any: `2 of 2 machines up, 1 limited · 0 tasks running · 2 waiting, 2 cannot be taken · 0 stuck`. `stuck` counts tasks of the last 24 hours that failed, asked for a person, were closed by the hub for being open too long, or sit with a machine that stopped answering (also older ones). A task that ended `needs_attention` asks for a person only while no repo owner has it and its pull request (or issue) is still open: one sent back to its owner is counted in `sent back to <owner> (N)` instead, and one whose pull request was merged or closed since is not counted at all (its row stays in **Failed** and reads `…, pull request merged since: …`). Cancelled tasks are not counted; the list under the count has one line per kind (`3 tasks failed in the last 24 hours`, `1 task needed a look in the last 24 hours`, `1 task is stuck on a machine that stopped answering`, `1 task was closed by the hub (open too long)`), and each of those lines is a button that opens the **Failed** tab with no filter, where those rows come first with a red `stuck` badge (hover it for why). The Work section opens on **Running**, or on **Failed** when nothing is running and something is stuck; it picks once, when the page loads, and a refresh never moves it.
   - **Down**: no machine answers, or none is set up. If the page itself cannot reach the hub it says so and shows when it last could.
2. **Machines**: one compact card each (#403), down and troubled machines first. The cards come from the hub's `[[worker]]` list, so a host appears by being listed there, with no code change; a `[[worker]]` that is missing from `hub.toml` has no card. A hub on a host of its own (no `[[worker]]` is local, on a loopback `status_url`, or a `status_url` that names the hub's host in full or one of its addresses) gets a card of its own marked `hub`; it is up while the page answers and is not counted in `N of N machines up`. When a worker runs on the hub's host (`local = true`, a loopback `status_url`, or a `status_url` naming the hub's host in full or one of that host's addresses; a name that only starts the same does not count) the hub gets no card of its own: that worker's card is marked `hub and worker`. Several workers on the hub's host stay several cards (one each); the mark goes to one that is on and answering. The hub-only card has no heartbeat rows, on purpose (the hub is not a reporting worker), and is counted in the Machines heading so the number matches the cards shown (a host shared by the hub and a worker has one card and counts once). The card is one or two lines: the name, one state, the atr version, what it is doing now (`working on <repo> #<n>: <title>`, `idle`, or why it is not working), one capacity line (`load 16% · 21.0 of 48 GB available · slots 1/2`: available memory, which is free plus easily reclaimable RAM, of the installed RAM; a worker on an atr that does not report its RAM says `21.0 GB available`), and a badge only when something is off (`atr behind the hub`, `atr newer than the hub`, `heartbeat late`, `slow to answer`, `lists differ from the hub`, `heavy load`, `low memory`). A machine that answers slowly or missed a read or two keeps its last good read and stays `Up` with the `slow to answer` badge, and the open card says why (`slow to answer: 1 of 3 checks missed; last answered 17 s ago`, `the last read took 6.6 s`, or `a read has been running for 7 s`). The page waits up to 4 seconds for its reads; a slower read goes on (up to 10 seconds) and is shown on the next refresh. A click (or Enter/Space on the focused card) opens it in place: the hardware, heartbeat and last `/status` read, what it can test, free disk, the 24 hour load chart, the load and memory gauges, the slots per class, what it runs now and its recent tasks. The page keeps which cards are open on that device, across refreshes and reloads. On a wide screen the closed cards sit side by side; an open card takes the whole row. When the hub publishes shared lists (`[shared_config] serve = true`), the open card also says whether that machine has them (`same as the hub`, `older than the hub's`, `its own (does not follow the hub)`); the last two put the page on `Needs attention`. States: `Up`, `Down` (not answering: three reads of its `/status` in a row failed, or a read failed and its last answer is older than three status polls), `Checking` (the hub's first read of it is still running), `Draining`, `Resting` (outside its `daytime_only` window; not a problem, even when the laptop is asleep), `Paused`, `Busy` (runner lock held or the host is under load), `Needs attention` (GitHub sign-in failing), `Limited` (the hub cannot hand it work, with the reason: for example GitHub intake is off on that machine), `Off` (`enabled = false`).
3. **Work** across all machines (shown below the top line, above the machine cards; rows the top line counts as stuck come first; below 600 px each row is a small block of `label: value` lines; the box keeps one height, about two thirds of the window, and its rows scroll inside it under a sticky header row, with the tabs and filters always at its top), as tabs with machine, provider and repo filters; each row with the machine, a reason in plain words and links to the issue and pull request:
   - **Running**: the latest progress line and for how long.
   - **Waiting**: queued on a machine ("waiting for app #12 to finish", "waiting for a free slot on m1"), handed to a machine that has not started it yet ("handed to m1, not started yet; the hub moves it if it has not started within 3 min"), or not placed at all ("no machine can take it yet: mhost: busy (coding); m1: outside its daytime window"). An issue that waiting will not place reads without "yet" ("no machine can take it: m1: GitHub intake off") and puts the page on `Needs attention` (`1 issue cannot be taken by any machine: acme/app #11`): every machine is out for a reason that needs a person (draining, turned off, not answering, GitHub intake off or sign-in failing, paused, not allowed for the repo, or without the repo or its label). A draining machine alone is still not a problem.
   - **Held**: on hold, with the hold reason.
   - **Failed**: needs a look, failed, or handed to a machine that stopped answering. The tab follows the range picker in the top bar, like Done: **24 hours** shows the last 24 hours, **7 days** the last 7, and **30 days** and **Custom** the last 30 days (`failed_1d` / `failed_7d` / `failed_30d` in `/hub.json`, capped); the tab says which (`Failed · 24 h`). The rows the top line counts as stuck come first in every window, with a `stuck` badge (`stuck` on the row in `/hub.json`, with the reason).
   - **Done**: what finished in the range picked in the top bar (24 hours, 7 days, 30 days or custom; UTC days), newest first; the tab says the range (`Done · 7 d`). The hub picks the rows by finish time from each worker's `/status` (`tasks.done` in `/hub.json?period=…`, at most 100 rows with the full count in `total`), and the machine, provider and repo filters apply to them. A worker lists only the tasks it still keeps, so a long custom range shows no more than that.
   A row that the hub moved says so ("Earlier: the machine did not start it in time, so the hub moved it").
4. **Providers** (under the machine cards, #403). At the top, the totals for the chosen range across every provider: tokens in (everything read), the share served from cache, tokens out, and the money caching saved where a provider reports cost. Then one row per provider, limited and cooling first: the name and model, a state badge only when it is not ready (`Limited`, `Cooling down`, `Degraded`, `Off`, with `on <machine>` when only some machines have it), how much quota is **left** as a bar (the tightest window fills it: `5h: 99% left · 7d: 89% left · resets …`; `quota reached · resets …` while it is limited; `usage left: not reported` once for a provider with no figure), and its tokens in, cached share and money saved for the range. These are the same figures, by the same rules, as `atr usage` and Telegram/Slack `/usage` (`in` is everything read, by each provider kind's rule: a codex input already holds its cache writes, other kinds add them; the cached share is cached over that, and a total is each provider's own figure, summed). A click opens the row: each plan window as a bar with its reset time (machines that report the same number share a bar; above 70% `getting full`, above 90% `almost used up`), running now out of the provider's parallel limit, tokens in / cached / out, runs, cost, its place in each class list (`atr:code 1st`), its state and model on each machine, and its tokens per day. Tokens per day (or per hour) for all providers, as a chart or a table, is one click further, under the rows. The range picker sits in the top bar beside the page title and stays in view while the page scrolls (#403); it has **24 hours** (the default on a device with no saved choice), **7 days**, **30 days** and **Custom** (a from and a to date, at most 92 days). The **Done** and **Failed** tabs and this section follow it (it is the page's one range control), and the page keeps the choice on that device (a choice saved as the old "This month" opens as 30 days). A change asks the hub again (`GET /hub.json?period=24h|7d|30d`, or `period=custom&from=YYYY-MM-DD&to=YYYY-MM-DD`; without `period` the hub answers the last 24 hours, and the old `period=month` is read as `30d`). Day ranges come from the hub's own copy of each worker's `GET /usage/daily` (UTC days, kept when a worker is down). **24 hours** is one bar per UTC hour, read from each worker's `GET /usage/daily?hours=24` at most once a minute while someone looks at that range; a worker on an atr older than that answer says `no hourly data from <machine>` and the rest still add up.
5. **Behind the scenes** (closed until clicked): what the hub did in the last day, how it is set up, and the hub's own log.

Times are in UTC with the display timezone's city in brackets, for example `11:05 UTC (15:05 Dubai)` (`display_timezone` on the hub; with `UTC` there are no brackets). Task names, raw states, labels and routing reasons are not in the main view; **Details** on a card or a row shows them.

**Where the data comes from.** Only each worker's `/status`, the hub's own lane rows and events, and the hub's log. The **last heartbeat** on a card is the last time that worker's `/status` answered the hub. It is not the heartbeat a worker pushes with `[hub_report]`: that one is shown by `atr worker list` (see [Reports, heartbeats and what is still polled](#reports-heartbeats-and-what-is-still-polled)). The hub's loop reads every worker each `status_poll_interval`; while the page is open the hub reads each worker again at most every 10 seconds, in parallel, with a 4 second timeout. Reading `/status` also keeps that worker's plan usage numbers fresh (at most one vendor read per five minutes; `ATR_PLAN_USAGE=off` turns it off), so the usage bars do not depend on any other page being open.

The data is `GET /hub.json` on the hub (404 anywhere else). The page and that URL are read-only and need no token, like the rest of the dashboard: anyone who can reach the hub's listener can read task titles, machine state and usage. Secrets are redacted.

### Who serves what

| Process | `/` | `/machine` | `/dashboard.json` | `/status` |
|---|---|---|---|---|
| Hub (`[hub] enabled`, role `hub` or `both`) | hub dashboard | this machine's own page, only when opened on the machine itself | yes | yes |
| Worker (`--role worker`) | the [worker's own small page](HUB.md#the-workers-own-page), only on the machine itself | 404 | 404 | yes |
| Worker with `[dashboard] worker_page = true` | the worker's own small page, only on the machine itself | this machine's full page, only on the machine itself | only on the machine itself | yes |
| Plain atr (no hub, role `both`) | this machine's page, as before | same page | yes | yes |

With an [assistant roster](CONFIG.md#roster-page) in its config, a process also serves `/roster` to whoever may read its `/dashboard.json` (the table's column). Each process shows its own bots only.

"On the machine itself" means a request to `127.0.0.1`, made from that machine, that did not come through a proxy: a request that arrives through Tailscale Serve (it carries `X-Forwarded-For` and the tailnet `Host`) gets 404, so does a connection from another machine whatever `Host` it sends, and a worker never opens the extra `[dashboard] bind` listener. That is a guard against showing the page by accident, not a login; the tailnet and the `--set-path /status` rule are what limit who can reach a worker.

`POST /hub/report` (a worker's pushed report) is answered only by an atr with `[hub] enabled`; any other atr answers 404. Workers on other hosts reach it at the same tailnet address as the hub dashboard.

**What a worker must expose to the hub:** `GET /status` and nothing else. Reporting is an outgoing call from the worker and opens nothing on it. It holds the worker's version, its tasks (with titles, reasons and links), the running list, `host.compute` (load, memory), `host.slots` (used and maximum per type), provider state and plan usage, `runner_lock` and `capabilities`. It has no secrets and needs no token.

### Moving an existing swarm to the one dashboard

1. Upgrade the hub, then the workers ([Upgrade order](#upgrade-order)).
2. Open the hub's page and check that every machine has a card with a recent heartbeat.
3. On each worker host run `atr service install --role worker` (it writes `ATR_ROLE` = `worker` into the service and reloads it when idle). Its full page is gone: `http://127.0.0.1:7420/` on that host is now the worker's own small page, and `curl http://127.0.0.1:7420/status` still answers.
4. On each worker host narrow Tailscale Serve to `/status` (commands under [Worker](#worker-every-host-that-runs-tasks)).
5. A host that is hub and worker in one process (role `both`) shows the hub dashboard at `/`; its own page is `http://127.0.0.1:<port>/machine` on that host.

Until step 3 a worker host that runs the default role `both` with no hub keeps serving its page as before, so nothing changes by upgrading alone.

## Smart router

When `[hub] enabled = true` (or `[hub.router] enabled = true`), the hub chooses provider, model, and worker per task from three local/read-only inputs (no new vendor API calls beyond the existing `plan_usage` meters):

1. **Task difficulty tier (`easy` / `normal` / `hard`).**
   - Explicit `difficulty:<tier>` or `tier:<tier>` labels override classification.
   - Otherwise monitoring/research/easy work (`research_labels`, or labels such as `easy`, `monitoring`, `digest`, `status`, `chore`, `trivial`, `mechanical`, `docs`, plus `[hub.router] easy_labels`) classifies as `easy`; `proof` classifies as `normal`; `coding` classifies as `hard`.
   - `easy` promotes `[hub.router] spark_provider` (default `spark`, the free Spark DeepSeek endpoint) first **within what the task's class list allows**. `hard` keeps the class provider list verbatim. The router never adds a provider outside the class list.
   - **Retry escalation:** each retry or move escalates one tier (`easy` -> `normal` -> `hard`), moving failed easy work off Spark onto paid providers automatically.
2. **Quota left in every window.**
   - Checks every active quota window a provider reports (`plan_usage` meters, stored `provider_usage`, and `[[provider.quota]]`), including both the 5-hour rolling window and the weekly / 7-day window (Claude `5h`/`7d`, agy `gemini_5h`/`gemini_7d` & `claude_gpt_5h`/`claude_gpt_7d`, Grok Build `weekly`).
   - Any active window at or above its threshold (`skip_at`, else `[hub.router] quota_threshold`, default `0.90`) skips that provider for new tasks and records which window tripped.
   - Providers with `unknown` usage (such as Spark or unprobed meters) are never skipped on that basis. Already-reset windows (`resets_at <= now`) are not skipped.
   - **`agy` model chain stays unchanged:** primary model id `gemini-pro-orchestrator-neon` (Gemini family, not the display label "Orchestrator (Neon)") -> `agy`'s Claude fallback models (`claude-sonnet-5-5-medium`, `claude-opus-5-5-medium`) -> next provider. `agy` has no OpenAI models and any OpenAI id is excluded.
3. **Host load (#185 compute-aware admission).**
   - Reuses #185 projection (`load_per_core`, free memory, heavy-run cap, `[hub.allowed_workers]`). A worker over its limits is skipped; when every eligible worker is over its limits the issue stays queued/unclaimed with a visible reason naming each worker.

**Strict pins always win:** `provider:` / `model:` labels, `--provider`, `--model`, and compare-arm pins bypass the router completely and record `strict pin: ... (router bypassed; host: ...)`. One writer per branch is unchanged.

**Visibility:** every decision stores a one-line reason (tier, windows checked / skipped, host load) in SQLite (`tasks.route_reason` and `hub_lanes.route_reason`) and surfaces it in `atr tasks <key>`, `atr hub cycles`, `/status`, and `dashboard.json` (`route_reason` on tasks and top-level `hub_routing`).

```toml
[hub.router]
spark_provider = "spark"
quota_threshold = 0.90
easy_labels = ["digest", "status-check"]

[hub.router.tiers]
easy = ["spark", "grok", "agy", "claude"]
normal = ["claude", "grok", "agy", "spark"]
hard = ["claude", "agy", "grok", "spark"]
```

## Operate

```sh
atr worker list                 # live check: up/down, [draining], slots, auth, memory, heartbeat age and last report; `allowed:` lines for [hub.allowed_workers]
atr worker add --name m1 --status-url https://m1.example.ts.net/status
atr worker drain --name m1      # no new lanes; in-flight lanes finish
atr worker undrain --name m1
atr worker remove --name m1     # entry only; host, token and tasks untouched
atr hub cycles [--all] [--json] # list open (or all) hub cycles
atr hub reset <repo>#<n>        # close a cycle and drop its rows
atr config shared [--json]      # shared class lists and repo list: version, and which workers differ
atr config class set atr:code claude grok --strict   # edit a shared class list (hub only)
atr config pull                 # on a worker: pull the hub's lists now
```

Each edit keeps comments, writes a backup beside the file (`<file>.bak`: `hub.toml.bak` for the hub's config) and SIGHUPs the hub.

On a host with two services the `atr worker …`, `atr hub …` and `atr config shared|class` lines read the hub's config: put `ATR_CONFIG=~/.config/atr/hub.toml` in front of them. With the default config they read `config.toml`, where the hub is off. `atr slots` and `atr config pull` are worker commands and use the default config.

A worker's task that stays `queued` with `waiting for a worktree slot: held by <task> (<reason>)` is not a hub matter: a finished task on that worker still has undelivered work in its worktree. On that worker, `atr slots` lists the holders and `atr slots release <task>` frees one without losing the work ([USAGE.md](USAGE.md#maintenance), [TROUBLESHOOTING.md](TROUBLESHOOTING.md)).

### Telegram (same actions, owner chats only)

| Command | Does | Confirm |
|---|---|---|
| `/drain <worker> [--cancel]` | hold that worker (name or `aliases`). In-flight lanes finish. `--cancel` stops them and the hub moves a lane when another worker may take the repo | no |
| `/undrain <worker>` | clear the hold | no |
| `/worker add <name> <status_url>` | check `/status`, then add | yes |
| `/worker drain <name>` / `undrain <name>` | same hold, after Confirm | yes |
| `/worker remove <name>` | delete the entry | yes |
| `/hub` (or `/hosts`) | hub and worker overview | no |
| `/status` | today's local tasks plus **Other hosts** (remote workers' running/waiting/held/needs-you tasks with links, or `unreachable`) | no |
| `/approve <key>` | keep agent test edits on a `needs_attention` task and re-run (`protect_tests` off for that task) | yes |
| `/hub cycles` | lanes the hub follows, with worker, state and detail | no |
| `/hub reassign <owner/repo> <issue>` | move the issue's still-assigned remote lanes to another worker on the next poll | yes |
| `/hub reset <owner/repo> <issue>` | drop the hub's rows for the issue (labels stay; re-apply an intake label to restart) | yes |
| `/config shared` (bare `/config` on a hub or a following worker) | shared config: version, class lists, repos, each worker's state | no |
| `/config class set <label> <providers> [strict\|loose]` / `class remove <label>` | edit a shared class list on the hub | yes |
| `/config repo add <owner/repo> <path> [name]` / `repo remove <name>` / `repo notify <name> <agent\|none>` | edit the shared repo list on the hub | yes |
| `/config pull` | on a worker: pull the hub's lists now | no |

`/drain` and `/undrain` are applied by the hub. When the bot runs in another process (the split layout: the bot in the worker service, the hub in its own), the bot sends them to its hub; see [Drain and undrain from chat on a split host](#drain-and-undrain-from-chat-on-a-split-host). Slack uses the same commands (a slash command, or with `[slack] word_commands = true` a direct message or an @mention in a `mention_channels` channel that starts with `drain`, `undrain` or `workers`, in any case). The sender must be on the owner allow-list. The hub reloads its config as part of the reply. `--cancel` marks every lane the hub gave that worker, started or not, and the next hub pass moves each one when another worker may take the repo, whatever its automatic-retry budget (`retry_once`); while no other worker can take it (busy, off hours, not allowed) the lane stays assigned and the hub tries again on each pass. A run of such a lane that the held worker starts meanwhile (it still sees its hand-over label) is stopped the same way when the hub sees it. A plain `/drain` without `--cancel` changes nothing for in-flight lanes: they finish, with the usual retry. Only `--cancel` stops a run: `/hub reassign`, with or without a plain drain, waits for a running lane on the hub's own worker to end before it moves it. Every undrain (`/undrain`, the confirmed `/worker undrain`, `atr worker undrain` on the hub) drops the `--cancel` move mark from lanes still waiting on that worker (they stay there with the usual retry) and the cancels not yet sent to it; a run already stopped stays stopped, and a `/hub reassign` mark stays. The hub's own worker stops those runs at once; a remote worker gets the task keys in every report reply until it acks the cancel or reports the task over. The request is kept in the hub's state db, so a hub restart does not lose it. A task that already finished keeps its result.

#### Drain and undrain from chat on a split host

`atr service install` puts the Telegram and Slack bot in the worker service and the hub in its own service, which has no bot. The recommended layout is the bot in the hub service ([below](#the-chat-bot-in-the-hub-service), `atr service move-bot hub`): there these commands run in the hub's own process and need nothing from this section. While the bot stays in the worker service, this forwarding is the fallback that makes the hub commands work from it. The bot then sends `/drain <worker> [--cancel]`, `/undrain <worker>` and `/hosts` to the hub it reports to (`[hub_report] hub_url`), at `POST <hub_url>/hub/command`, and shows the hub's reply. The hub applies them exactly as its own `/drain` does (the same `--cancel` handling, the same undrain cleanup) and reloads its config. In a Telegram chat a message that is exactly `drain <worker>`, `drain <worker> --cancel` or `undrain <worker>` is that command, so the assistant does not answer it with a guess (Slack: with `[slack] word_commands = true`).

It needs one key, the same on both sides (off until set):

```sh
openssl rand -hex 32 > ~/.config/atr/hub-command.token
chmod 600 ~/.config/atr/hub-command.token
```

| Where | Setting |
|---|---|
| hub (`hub.toml`) | `[hub] command_token_file = "~/.config/atr/hub-command.token"` |
| worker that runs the bot (`config.toml`) | `[hub_report] command_token_file = "~/.config/atr/hub-command.token"` |

On one host both name the same file. For a hub on another host, copy the key to a file on the worker host. Then SIGHUP or restart both services. The bot sends the key only over `https://` or to a hub on loopback (`http://127.0.0.1:…`); atr never logs or shows it. The owner allow-list is still checked by the bot, before anything is sent.

The reply says what happened. It never claims a change that did not happen:

| Reply | Meaning |
|---|---|
| `… set [hub_report] command_token_file here and [hub] command_token_file on the hub …` | no key on the bot's side; nothing was sent |
| `the hub refused the key …` | the two files hold different keys |
| `the hub does not take chat commands: …` | the hub has no `command_token_file`, or cannot read it |
| `hub not reachable at …` | nothing answers at `hub_url` (hub down); nothing changed |
| `no answer from the hub … check /hosts` | the hub took the request but did not answer in 20 seconds; look before trying again |
| `… has no /hub/command (an older atr)` | the hub runs an older release: upgrade it, or run `ATR_CONFIG=~/.config/atr/hub.toml atr worker drain --name <worker>` there |
| `the hub at … is an older atr that does not take … from chat` | the hub takes `/drain` from chat but not this command yet: upgrade it |

`/hosts` (also `/hub` and `/swarm`, and its Refresh button) and `/hub cycles` go the same way, with the same key, and show the hub's view: `Hub: enabled`, each worker's state and version, the queue and the cycles as the hub sees them, under a line `from the hub at <hub_url>`. When the bot cannot get that view (no key, wrong key, hub down, an older hub) it shows its own process's card or cycles under one line `hub view not available (<why>); this process's own view`. Nothing changes either way. That local card says `Hub: in another process (this one reports to <hub_url>)`, never just "not a hub".

`/hub reassign <owner/repo> <issue>` and `/hub reset <owner/repo> <issue>` keep their Confirm card (it names the hub they go to); the tap sends them to the hub, which applies them to its own state db exactly as its own bot does. The same replies as above apply, with `check /hub cycles` when the outcome is not known.

Mixed versions: a newer bot with an older hub gets one of the two "older atr" answers above and changes nothing; `/hosts` and `/hub cycles` then show the bot's own view with that note. An older bot with a newer hub answers that drain and undrain run on the hub, as before. `/worker drain` and `/worker undrain` (the Confirm card) still edit the config of the process that runs the bot; on a split host use `/drain` and `/undrain`.

#### The chat bot in the hub service

The hub service can run the Telegram and Slack bot itself: turn the bot on in `hub.toml` and off in `config.toml`. It is off in `hub.toml` by default (`atr service install` leaves the bot in the worker service), so nothing changes until you move it. A worker with its own bot and no hub, and a single process (role `both`), work as before.

| Where | Setting |
|---|---|
| hub (`hub.toml`) | `[telegram] enabled = true` (and `bot_token_env`, `allowed_chat_ids`), `[slack] enabled = true` (and its token settings, `allowed_user_ids`) |
| worker (`config.toml`) | `[telegram] enabled = false`, `[slack] enabled = false`. Keep `[telegram] bot_token_env` and `allowed_chat_ids`, and `[slack] bot_token_env` (with the token in `shadow.env`), there: the worker uses them when it has to send a card itself and for the reply to the Telegram chat or Slack DM or thread that started one of its tasks (below) |

One command does both edits: `atr service move-bot hub` (`--dry-run` first). It turns the bot off in `config.toml`, waits until the worker service has let the token go (a running service reads its changed config within seconds), then turns it on in `hub.toml`, adding the `[telegram]` / `[slack]` keys `hub.toml` does not have yet, and waits until the hub service has taken it. The bot is never on in both files, nothing is restarted and no task is interrupted. Both files are saved first in a new folder `~/.config/atr/move-bot-backup/<UTC time>/`, one per run. A run stopped halfway (Ctrl-C) leaves the bot off in both files; the next `move-bot` run, in either direction, finishes it. It exits 1 when a service did not hand over in time (the files are moved; it says which service to restart). It refuses, and changes nothing, when `hub.toml` names another token (`bot_token_env`, `token_file`, `app_token_env` or `api_base`): that would be another bot, not a move. `atr service move-bot worker` moves it back the same way (the rollback). When it says no process took the token, the service it moved to is not running or has no token in its environment: `atr service restart --only hub` (the services read `shadow.env` only at start). Steps and rollback: [runbook](runbooks/HUB-MIGRATION.md#move-the-chat-bot-to-the-hub-service).

By hand it is the same two edits; then `atr service restart`. The bot in the hub runs `/drain`, `/undrain`, `/hosts` and `/hub cycles` / `/hub reset` itself, in the process that has the hub's config and state: no `command_token_file` is needed for them. The hub runs no tasks: it hands the task commands to a worker ([Task commands through the hub](#task-commands-through-the-hub), below; that needs the key), and chat with the assistant, its commands and `/watch` to the worker that runs the assistant ([The assistant through the hub](#the-assistant-through-the-hub), below; the same key). `move-bot` does not write the key: when it is missing it ends with a `note:` saying so, and `atr doctor` warns with a `chat bot key` line while the bot is on in `hub.toml` and `[hub] command_token_file` is unset or unreadable, or the worker on the same host reports to the hub without the same key in `[hub_report] command_token_file` (it never shows a key). A worker on another host is not checked from here; the hub's bot names it in its reply.

`/tasks`, `/usage`, `/shadow`, `/repos`, `/providers`, `/enable`, `/disable`, `/doctor`, `/tokens` and `/diag` from the hub's bot ask the workers too, with the same key ([Listings and provider switches through the hub](#listings-and-provider-switches-through-the-hub), below). `/config`, `/pause` and `/resume` stay with the hub service: they change `hub.toml` and the hub's own intake.

**Task alerts go out through the hub's bot.** A hub with its bot on says so in every answer to a worker's report (`chat_alerts: true`). A worker that reports to it over HTTP (`[hub_report] hub_url`) and has no bot of its own (`[telegram]` and `[slack] enabled = false` in its `config.toml`) then leaves its task alert cards (failed, needs attention, held, stalled, done, cache miss, …: every card of a task's run) to the hub: each card is kept in the worker's state db and rides on its next reports until the hub answers that it stored it. The hub writes it to its outbox (its state db) before it answers and hands it to its own bot at once, which sends it to Telegram and Slack with the hub's `events` and `alerts` filters. One card is sent once, also when a report comes again. `atr status` on the worker shows `task alerts: sent by the hub's chat bot`.

The worker sends a card itself, with its own settings (Telegram can send without its bot on; Slack cannot), when the hub refuses it (its bot was turned off), when the hub has not taken it after 10 minutes (hub down), and always when the hub does not say `chat_alerts` (an older hub, or one without a bot). A worker with its own bot on keeps sending its own cards. `[notify.tincan]` pings stay with the worker; the reply to the chat or thread that started a task goes through the hub too ([below](#task-commands-through-the-hub)). Other notices (upgrade done, waiting for input, hooks) are still sent by the worker. With `[telegram] report_back = true` a task started from Telegram or Slack also gets the worker's own line in the chat, DM or thread that started it, next to the hub's card; a Slack reply needs only the Slack bot token on the worker, not `[slack] enabled` (without the token the worker logs `slack task reply not sent`). Mixed versions: an older worker sends its own cards; an older hub never says `chat_alerts`, so a newer worker sends its own.

#### Task commands through the hub

With the bot in the hub service, task commands work from chat without the bot sharing a machine with the task. The hub picks the worker and sends the command to it at `POST <worker>/worker/chat` (the worker's `status_url` without `/status`); the worker runs it with its own config and state, exactly as its own bot would, and answers with the messages that bot would have sent. The hub's bot sends them. Buttons in them (Confirm, Retry, the task card's actions) are kept on the hub, so a tap goes back to the same worker.

| Command | Goes to |
|---|---|
| `/add [repo] …`, `/code <repo> …`, `/test <repo> …` | a worker whose `/status` lists that repo (its `[[repo]]` name, or the GitHub `owner/repo`), the lighter one when two have it; never a drained or held one. `/add` with no repo (answer-only, `host`): the lightest worker that answers. A bare `/code` or `/test` with more than one worker shows one repo picker over all workers. `/test <repo> #N` stays on the hub when the hub knows that repo (it puts the proof intake label on) |
| `/task`, `/diff`, `/steer`, `/cancel`, `/retry`, `/approve`, `/pr` `<key>` | the worker that has the task: the one a card or reply from the hub named, else the one whose `/status` lists the key, else the only worker. Name it outright with `<worker>/<key>` (`/retry m1/app-12`) |
| a reply to a task message the hub's bot sent for a worker | that worker, as a follow-up on the task |
| a tap on a worker's button | that worker |
| `/status` | answered by the hub: the workers' tasks under **Other hosts** |

The task's own replies come back the same way: a worker that leaves its cards to the hub (above) also leaves the reply to the chat that started a task (the task's answer, its pull request link, and with `[telegram] report_back` the failure line) to the hub's bot, when the hub says it sends replies for that front end (`chat_replies` in its answer to a report). The hub sends it only to one of its own `allowed_chat_ids`, or a Slack DM or a `mention_channels` thread; anything else it refuses, and the worker sends it itself, as it does when the hub has not taken it after 10 minutes (hub down). A Telegram reply keeps the task card's own buttons (Task, Diff, Full Log, Retry, Cancel, Open PR, Switch provider) and links; a Slack reply is text only, as a worker's own Slack task reply is. A reply the worker sends itself has no buttons (they only work on the hub's bot); a worker that cannot send it (no bot token, or the chat is not in its `allowed_chat_ids`) keeps it and tries again on each report, for a day at most. A `/diff` or Full Log too long for a message comes back as a file sent by the hub's bot on Telegram, and as the start of the text with a note on Slack.

It needs the same key as for `/drain` from a worker's bot, the other way round, and one more setting on each worker:

| Where | Setting |
|---|---|
| hub (`hub.toml`) | `[hub] command_token_file` (the key file) |
| each worker (`config.toml`) | `[hub_report] command_token_file` (the same key), `[hub_report] hub_url`, `[telegram] allowed_chat_ids` (the chats it may answer) |

The hub sends the key only to an `https://` or loopback `status_url`. With `hub_url` and the key set, a worker takes Telegram and Slack tasks from the hub with its own bot off (an explicit `[[source]]` entry for `telegram` or `slack` still decides).

The reply says what happened and never claims a change that did not happen:

| Reply | Meaning |
|---|---|
| `… Set [hub] command_token_file on the hub and [hub_report] command_token_file on worker <name> …` | no key on the hub; nothing was sent |
| `worker <name> refused the key …` | the two files hold different keys |
| `worker <name> refused it ([hub_report] command_token_file is not set on this worker)` | the worker has no key |
| `worker <name> refused it: chat <id> is not in [telegram] allowed_chat_ids on this worker …` | add the chat on the worker |
| `worker <name> is not reachable at … Nothing was queued.` / `no worker is reachable …` | the worker is down; nothing was queued |
| `repo <x> is only on <worker> (drained or held) …` | `/undrain` it first, or wait |
| `no answer from worker <name> … it may or may not have done it` | look with `/status` or `/task` before trying again |
| `worker <name> has no /worker/chat (an older atr). Upgrade it.` | the worker runs an older release |
| `worker <name> at … did not show a certificate this hub trusts …` | the worker's `https://` certificate is not valid for that name or not from a trusted issuer; nothing was sent |
| `which worker has <key>? Send it as <worker>/<key> …` | the hub cannot tell; name the worker |

Mixed versions: a newer hub with an older worker gets the "older atr" answer and changes nothing; the older worker sends its own task replies (it never holds one for the hub). An older hub never says `chat_replies`, so a newer worker sends its replies itself. No wire field was removed and the state dbs are unchanged, so hosts can upgrade one at a time.

#### Listings and provider switches through the hub

The hub service runs no tasks and uses no providers, so its own `/tasks` or `/providers` would say little. Its bot asks the workers instead, over the same route and key as the task commands (`POST <worker>/worker/chat`):

| Command | Goes to | The reply |
|---|---|---|
| `/tasks`, `/usage`, `/shadow`, `/providers` (the list) | every enabled worker, at once | one message per worker, starting with `worker <name>`; its buttons (the `/tasks` tabs, Next and Inspect, the `/usage` ranges) answer from that worker and keep the label |
| `/repos`, `/doctor`, `/tokens`, `/diag <command>` | the hub service and every enabled worker | the hub service's own part first (`hub service`: its `hub.toml` repos, its GitHub token, its health), then one message per worker |
| `/diag hub cycles`, `/diag worker list`, a `/diag` the hub refuses | the hub service only | as before |
| `/enable`, `/disable` `<worker>/<provider>`, `/providers add\|enable\|disable\|move\|model <worker>/<provider> …` | that worker | that worker's own Confirm card, under `worker <name>` (its result keeps the label); it changes that worker's state db or `config.toml`, never `hub.toml`. With one worker the name may be left out; with more, or a name that is no enabled `[[worker]]`, the reply asks which |

`/providers` (the list) starts with one line for the chat assistant (#500): `Chat (worker <name>): <order>`, the last `Chat:` line of the answer from the worker that runs the assistant (`[hub] assistant_worker`, `hub-host`, or the worker the hub picked or would pick; asking does not save a pick), since the turn runs there with that worker's own `[telegram.assistant]`. The hub's own `[telegram.assistant]` is not used, except with `assistant_worker = "local"` ([the assistant in the hub service](#the-assistant-in-the-hub-service)): then the line is `Chat (hub service): <order>` and the hub service's own list comes before the workers'. When there is no such worker, or it did not answer, the line says so. Each worker's part keeps its own `Chat:` line.

A drained or held worker still answers a listing. A worker that is down or older leaves only its own part out: the last message is `No answer to <command> from:` with one line per worker (`worker <name> is not reachable at …`, `worker <name> runs an older atr that does not take <command> from the hub. Upgrade it.`). The hub's owner list (`[[telegram.agent.owner]]`) holds for a provider switch as for a task command; reading is open to every allowed chat. Each worker answers only chats in its own `[telegram] allowed_chat_ids`.

Mixed versions: an older worker answers these with the "older atr" line and the rest of the workers answer as usual; task commands to it work as before. An older hub answers them for itself, as before. Nothing on the wire was removed, so hosts can upgrade one at a time.

A worker on another host is reached at its `status_url`, which must be `https://` for the hub to send the key (a TLS terminator in front of the worker, such as Tailscale Serve, passes the name the hub used: add it to the worker's `allowed_hosts`). A certificate the hub does not trust stops the request before anything is sent: `worker <name> at … did not show a certificate this hub trusts (…). Nothing was sent.`

#### The assistant through the hub

The hub service runs no tasks, so an assistant turn does not run there unless `[hub] assistant_worker = "local"` ([below](#the-assistant-in-the-hub-service)). With the bot in the hub service, chat with the assistant (plain text, `@provider …`, a reply to one of its answers), its commands (`/new`, `/model`, `/task_model`, `/assistant`; with the agent on `/whoami`, `/memory`, `/remember`, `/forget`, `/note`, `/soul`, `/brain`; `/items`, `/item`, `/done`, `/needs_you`; `/remind`, `/every`, `/when`, `/automations`, `/automation`; `/skills`, `/skill`; `/suggestions`) and the taps on its buttons go to ONE worker, the assistant's worker, over the same route and key as the task commands (`POST <worker>/worker/chat`). `/help`, `/status`, `/label` and the hub commands stay on the hub.

| `[hub] assistant_worker` | The assistant's worker |
|---|---|
| empty (default) | the hub picks one: the worker on the hub's own host (a loopback `status_url`) when it is up, else the first enabled worker that is up and takes new work. It keeps that worker while it answers, and moves to another only when it does not take the connection; the chat is told both times |
| a `[[worker]]` name | that worker, always. When it is down nothing is sent and the reply says so |
| `hub-host` | the worker on the hub's own host (the first enabled `[[worker]]` with a `127.0.0.1`, `localhost` or `[::1]` `status_url`) |
| `local` (or `hub`) | no worker: the hub service runs the assistant itself ([below](#the-assistant-in-the-hub-service)) |

The worker runs the turn with its own config and state: its `[telegram.assistant]` (on or off, providers), `[telegram.agent]` and its memory folder, `[telegram.items]`, `[telegram.automations]`, `[telegram.skills]` and `[telegram.suggestions]`, its workspace `<worktree_root>/_src/assistant`, and its own conversation (`tg<chat>`, `sl_<channel>`). Paths are that host's. The same tables in `hub.toml` only decide which commands the hub's menu shows. So the conversation, the agent's memory, the items and the reminders live on the assistant's worker: a worker the hub moves the assistant to starts with its own. Pin it with `assistant_worker` to keep them in one place.

Which host runs it is said in the chat: the first answer after the hub picked a worker is a line `The assistant runs on worker <name> …` (or `The assistant moved from worker <a> (not reachable) to worker <b> …`), an answer to a command ends with `(assistant on worker <name>)`, and the assistant's answer ends with `<provider> · <seconds>s · on worker <name>`.

The answer, and everything else the assistant's worker sends to a chat on its own (watch cards, reminders, an item's question, a retry line), rides on that worker's reports to the hub, as a task's reply does ([above](#task-commands-through-the-hub)): the hub's bot sends it (Markdown as Telegram HTML; a long answer in up to 6 parts, the rest cut with a note) and then takes down its "thinking" message. The worker sends the report as soon as the answer is held, and the hub sends a stored answer at once on its own short pass, not after its next GitHub and worker reads (#540). An answer that never reached Telegram stays in the hub's outbox, with the "thinking" message up, and is tried again 5 s later, up to three tries; then the message says the answer could not be delivered. An answer whose delivery is unknown is not sent again. An answer that arrives before the hub's bot has posted the "thinking" message for that turn can leave that message up until the next answer or the hour limit below. A "thinking" message with no answer after an hour (its worker went away, or the answer never reached the hub) says so (and loses its Cancel button), unless the hub still tends its turn (a long run, with `assistant_hosts`); a late answer is still sent. When that edit keeps failing for another hour, the message is taken down and the note goes as a new message. Each part of a long answer is sized on its HTML, so a part is never cut inside a tag. A Telegram private-chat topic keeps its own session on the worker (`tg<chat>_t<topic>`) and gets its answer in that topic. A report carries the worker's key (`[hub_report] command_token_file`, only to an `https://` or loopback `hub_url`); with it, the hub keeps the buttons of these messages (the assistant's Confirm, watch's Retry and Switch provider, an item's quick replies) so a tap goes back to that worker. A report without the key, or with another key, is a doorbell only when the hub has `[hub] command_token_file` set: the hub stores nothing of its messages and the worker sends them itself; a hub with no key keeps only links. When the hub is down, the worker sends them itself after 10 minutes if it has a bot token (without buttons), else keeps them for a day.

##### Chat turns on the least loaded worker

A worker busy with builds holds a new assistant turn in its queue like any task (its `[host]` gate), so a chat on that worker waits for minutes while others sit idle. `[hub] assistant_hosts` (#525) places each turn again from the load and memory the workers report on `/status`:

```toml
[hub]
assistant_hosts = ["hub", "least_loaded"]  # the worker on this host first, else the lightest
assistant_move_after = "60s"               # a turn queued this long on a busy worker moves
```

| Entry | Worker |
|---|---|
| `hub` (or `hub-host`) | the worker on the hub's own host (a loopback `status_url`); the hub service itself runs no turns |
| `least_loaded` | the lightest worker: lower load per core, then more available memory, then fewer tasks. Each chat's (and topic's) last worker keeps the turn while it is not busy, so its warm session and prompt cache are used |
| a `[[worker]]` name | that worker |

The first entry with a worker that is not busy takes the turn. Busy means the worker's host gate would hold a new turn now (`/status` `host.waiting`: load, memory, pressure, swap or cooldown) or its load per core is over its `[host] max_load` (else the hub's `placement_max_load`). When every listed worker is busy, the lightest of them takes it. A drained or held worker only takes it when no other is up. An entry that names no worker that is up is skipped; when no entry matches one, the lightest worker takes the turn. Empty (the default) keeps the table above (`assistant_worker` or the hub's kept pick); `assistant_hosts` wins when both are set.

The Telegram "thinking" message then shows the turn's state, edited in place every few seconds until the answer replaces it:

| Message | Meaning |
|---|---|
| `⏳ <agent> is thinking… (worker <name>)` | the worker took the turn or started its run |
| `⏳ queued on worker <name>: <why>` | it waits there; `<why>` is the worker's own reason (`CPU load 12.00 on 8 cores > 1.00 per core`, `available memory …`) |
| `⏳ queued behind the current reply on worker <name>…` | the chat's previous turn still runs there |
| `… moved from worker <name> (<why>)` | the turn left that worker, and why (`queued 61s: CPU load …`, or the worker was busy when the message came) |

A turn still queued after `assistant_move_after` (default `60s`, `0` = never) moves to a worker that is not busy: the hub asks the old worker to drop it (`POST /worker/chat`, kind `move`; it does only while the turn has not started) and sends its messages to the new one, oldest first, as one message in one request; if the new worker does not take it, they go back to the old worker, where the turn stays. The hub reads the workers' `/status` every 30 s while `assistant_hosts` is set, so placing a turn uses that read, not one inside the turn; a turn's worker is read outside the chat's lock, and a read that failed is not acted on. A worker where the chat already has a turn queued or running is never moved to. When the turn goes back to the old worker, that worker takes back the messages it dropped (by the drop's mark), so nothing is sent twice; a hand-back whose answer is lost is asked again like a drop. Messages the hub kept meanwhile go to where the turn stays, tried again on every pass until they get there; each carries an id the worker takes once, so one whose answer was lost is never taken twice. A drop that does not settle in a day is undone: the old worker takes its messages back. A drop whose answer is lost is asked again (before any new message of that chat is sent anywhere): each drop has its own mark, so the worker gives the same messages plus any still queued, or says the turn already ran there, and nothing is sent twice or left behind. While that drop stays unsettled a new message of the chat waits on the hub with the turn (nothing is sent for it yet): it goes with the turn where it moves, or to the old worker when the drop never landed there. A lost answer from the new worker is checked on its `/status` before anything goes back. A follow-up sent while the chat's turn waits or runs goes to the same worker and joins it, so the chat stays one session and a move carries every message. A turn queued behind the chat's reply still running there shows `queued behind the current reply…` on the same "thinking" message (edited, not a second one) until that reply ends; the reply's answer then leaves the message up for it, and its own wait (and `assistant_move_after`) starts then. A turn that started, or a worker older than this release, keeps it. A turn moves at most twice and never back to the worker it left. Each worker keeps its own conversation, memory, items and reminders: a moved chat starts a fresh session on the new worker (a cold cache beats a four-minute wait). Slack turns are placed the same way, but their message does not change, they are never moved, and a Slack follow-up is placed again on its own. A turn longer than one chat request (4096 bytes) stays where it is. Messages of one chat never overlap a move: a message sent while its turn moves waits a moment and goes where the turn went.

##### The assistant in the hub service

`[hub] assistant_worker = "local"` (#549; `"hub"` is another name for it) makes the hub service run Telegram and Slack assistant turns itself, in process. Nothing goes over `POST /worker/chat` for chat, so a hub host with provider CLIs installed needs no worker for it, and a worker connection that drops does not lose a chat turn.

```toml
# hub.toml
worktree_root = "/home/user/.local/share/atr/hub/work"  # its own, when the worker on this host ran the assistant before
[hub]
assistant_worker = "local"
[telegram.assistant]
enabled = true
providers = ["claude"]   # [[provider]] entries in hub.toml, logged in on the hub's host
```

- The hub uses its own `hub.toml` and state: `[telegram.assistant]` and its providers, `[telegram.agent]` persona and memory folder, items, automations, skills and suggestions, sessions in its own state db, and the workspace `<worktree_root>/_src/assistant`. A chat that ran on a worker before starts a fresh session on the hub. `atr doctor` on `hub.toml` warns when the hub's `worktree_root` is the worker's (the `config.toml` beside it).
- The hub's scheduler starts these chat turns and nothing else; the answers go out with the hub's own bot token, without the `on worker` footer.
- The assistant's commands (`/new`, `/model`, `/assistant`, the agent's, items', automations', skills' and suggestions' commands) and its buttons are answered by the hub. `/watch` still goes to every worker (it watches their tasks).
- Task commands, replies to task messages, taps on a worker's buttons, the listings and the hub commands (`/status`, `/hosts`, `/drain`, `/undrain`, `/hub …`) work as before. A task command the assistant proposes (`/code`, `/test`, `/add`, …) goes to a worker like a typed one, and the Confirm card is that worker's.
- Asked in plain words to stop a worker taking work, the assistant proposes `/drain <worker>` (or `/undrain <worker>`) as a Confirm card; the tap applies it on the hub. Words after the worker's name ("till tomorrow") are left out: a drain has no end time, so undrain it when you want the worker back. (An assistant on a worker proposes the same card, and its Confirm sends the drain to the hub over `POST /hub/command` with the `[hub_report] command_token_file` key.)
- `/providers` starts with `Chat (hub service): <order>`, then the hub service's own provider list, then each worker's. `atr doctor` on `hub.toml` has a `hub assistant` line with that order; it warns when `[telegram.assistant]` is off, a listed provider is not an enabled `[[provider]]` in `hub.toml`, or `assistant_hosts` is set (ignored in this mode).
- A `[[worker]]` named `local` or `hub` keeps the older meaning: the setting names that worker.

Without it (a hub with no provider CLIs), chat goes to a worker as above. A forwarded chat turn (`POST /worker/chat`, kind `chat`) is sent once more when the connection is reset (a kept connection the worker closed), with the same message id, so a worker that already took it does not queue it twice; a second reset is reported as before. A task command or a tap is not sent again, so it never runs twice.

`/watch [on|off|status]` goes to every enabled worker: each one watches its own tasks and posts its cards to this chat through the hub; the reply lists what each worker said. A worker needs `[telegram.watch] enabled = true` (and the assistant on, for diagnoses) in its own config.

On each worker that runs the assistant (`config.toml`): `[telegram] enabled = false` with `allowed_chat_ids` (and `[slack]` user ids for Slack), `[telegram.assistant] enabled = true` and its providers, `[hub_report] hub_url` and `command_token_file`. On the hub: `[hub] command_token_file`, and `assistant_worker` or `assistant_hosts` if you want to choose.

| Reply | Meaning |
|---|---|
| `the assistant runs on worker <name> ([hub] assistant_worker): worker <name> is not reachable at … Your message was not sent.` | the pinned worker is down |
| `no worker that can run the assistant is reachable (…), so your message was not sent.` | no worker is up |
| `[hub] assistant_worker = "<x>" is not an enabled [[worker]] …` | fix the name |
| `worker <name> runs an older atr that takes no assistant chat from the hub. Upgrade it.` | that worker is older than this release |
| `Assistant is off. …` `(assistant on worker <name>)` | the assistant is off in that worker's `config.toml`: turn it on there (`/config` from the hub's bot changes `hub.toml`) |

Mixed versions: a newer hub with an older worker gets the "older atr" answer for chat and changes nothing; task commands work as before. An older hub answers chat with "runs no tasks". A newer worker reporting to an older hub sends the key header, which the older hub ignores. No wire field was removed and the state dbs are unchanged, so hosts can upgrade one at a time.

**One bot token, one receiver.** Telegram hands each update to one `getUpdates` poller and Slack each event to one of the open Socket Mode connections, so two processes on one token lose messages. Before it polls (Telegram) or opens its socket (Slack), atr takes a lock file beside its config, named `.atr-telegram-bot-<hash>.lock` or `.atr-slack-bot-<hash>.lock` (a hash of the token, never the token). `hub.toml` and `config.toml` sit in the same folder, so they share it. A second process with the same token turned on does not receive; it logs this error, again every 10 minutes:

```
ERROR telegram: another atr process on this host already receives for this bot token, so this one does not. One bot token has one receiver: …
```

It keeps sending its own alerts, and it takes the bot over (log: `this one receives now`) within about 30 seconds after the first process stops. Turn the bot off in one of the two files (`atr service move-bot hub` or `worker` does it). `atr doctor` fails a `chat bot` line when one token is on in both `config.toml` and `hub.toml`, and otherwise says which service runs each bot. A second poller on another host does not see the lock; Telegram answers it with HTTP 409, and atr logs `Another process polls this bot token (or a webhook is set)` as an error and waits a minute between tries. Slack accepts a second connection from another host without an error, so check that only one host has the Slack bot on.

### Upgrade order

The **hub goes first**; a worker follows only once the hub runs the new version, and a worker never runs a newer atr than its hub (that is not supported).

1. `atr upgrade` on the hub host. A hub restart is safe at any time: lanes persist. On a host with both services this also upgrades that host's own worker (one binary).
2. Check that the hub runs the new version: `ATR_CONFIG=~/.config/atr/hub.toml atr status` or the hub dashboard footer.
3. For each other worker, one at a time: `atr worker drain --name <w>` (or `/worker drain`), wait until `atr worker list` shows it idle (running 0), `atr upgrade <hub version>` on that worker host, then `atr worker undrain`.

A release whose notes say `LOCKSTEP` (all hosts must upgrade together) or `WORKERS-FIRST` is the exception: it is rolled out by hand, in the order its notes give.

`atr upgrade` and `atr service restart` manage both services of a host: within that host they restart the worker service first and the hub service last, and they refuse, touching nothing, while that host's worker has running, queued or open-session work (a queued task would start the moment the service came back). `atr upgrade` checks before it downloads. `atr service restart --only hub` restarts just the hub and never interrupts a task. `atr upgrade --no-restart` swaps the binary and leaves both services on the old version until `atr service restart`. `--force` on `atr service restart` restarts a busy worker and interrupts its task. No `launchctl kickstart` by hand.

Mixed versions are fine during an upgrade. A worker that reports to a hub older than the report route gets `404`, logs one warning and keeps working; the hub follows an older worker by polling.

To see which machines are behind: `atr worker list` or `atr status` on the hub (`hub heartbeats: m1 heartbeat 12s ago, atr 0.1.80 (behind the hub)`), the badge on the hub dashboard, or `atr doctor` on either side (`hub version <worker>` on the hub, `hub version` on a worker, which also prints the `atr upgrade <version>` to run). A worker learns the hub's version from the answer to its report, so it shows it within one heartbeat ([HUB.md](HUB.md#outcomes)).

**Service files after an upgrade.** `atr upgrade` replaces the binary and restarts the services; it does not rewrite the plists or units that are already installed. When a new atr changes what goes into them, run `atr service upgrade` on the host after `atr upgrade` (`--dry-run` first shows what would be written): it writes the files again with the same role and config, keeps the old ones as `<file>.bak`, saves both state dbs to `~/.local/share/atr/service-upgrade-backup/` and reloads the services that changed, the worker first (only when idle) and the hub last. A file that is up to date is left alone and its service keeps running. Details: [USAGE.md](USAGE.md#maintenance).

**State dbs across an upgrade.** Each service has its own state db: the worker's `state.db` and the hub's `hub-state.db`. A version that changes the schema migrates a db the first time it opens it. The steps run as one: a migration that fails leaves the db at the schema it had. Nobody has to copy a db by hand first:

- **`atr upgrade` saves both.** Before it replaces the binary it copies, to `~/.local/share/atr/backup/`, the binary, the config it was run with and that config's state db (`atr`, `config.toml`, `state.db`), and the other config of the host with its state db in a folder of its own (`hub/hub.toml` and `hub/hub-state.db`; `worker/…` when the command was run with `hub.toml`). `backup.json` there lists each db and where it belongs. The command prints every state db it saved, by file, and the command that restores them: `atr rollback` puts back the binary, the configs and all of those dbs, so the tasks since the upgrade are gone from them. It checks that the worker is idle before it restores anything, and then restarts both services without opening the restored dbs (the newer binary that runs the command would migrate them again). If a copy cannot be written, the upgrade stops before the binary changes.
- **The new atr keeps a copy of its own.** `atr upgrade` is run by the old binary, and a new binary can also arrive through `install.sh` or `atr upgrade --no-restart`. So the binary that migrates a db copies it first, to `<db>.schema-<n>.bak` beside it (`state.db.schema-8.bak` for a db that 0.1.75 left: that version's schema is 8), and logs the file and the command that puts it back (`atr logs`, or the terminal when a command was the first to open the db). One copy per db is kept, the newest. If the copy cannot be written, nothing is migrated and atr does not start: free space beside the db and start it again.
- **An older atr refuses a newer db.** Every command and the service stop with `atr <version> needs state db schema <n>, but <db> is schema <m> (a newer atr wrote it)`, followed by the way out, and change nothing. `atr doctor` shows it as `FAIL state db` (`state db (hub)` for the other db of the host). The way out is one of two: `atr upgrade` again, or the db from before the migration (`atr rollback`, or the `.schema-<n>.bak` copy with the command the message prints, with the services stopped). To look at such a db without changing it, `atr --allow-newer-db doctor`: the flag opens it read-only and is accepted only by `doctor`, `status`, `tasks`, `usage`, `logs`, `slots`, `hub cycles` and `worker list`.

An atr from before #283 (0.1.75 and older) does neither: its `atr upgrade` saves only the state db of the config it is run with, and it opens a newer db without a word. Upgrading from one is still covered by the copy the new atr makes. Going back to one needs that copy put back. `atr rollback` to 0.1.75 restores the worker's `state.db` from the backup 0.1.75 made, but the hub's `hub-state.db` is not in that backup: put `hub-state.db.schema-8.bak` back by hand, with the hub stopped. Otherwise a 0.1.75 that runs on a schema 10 db (`tasks.finished_at`, #246) neither sets nor clears `finished_at`, and finish times are wrong once a newer atr reads that db again. Mixed versions across machines are fine: a hub reads `finished_at` from a worker that has it and `updated` from one that does not.

### Follow the hub's version

Opt-in, off by default (#418): with `[upgrade] follow_hub = true` on a worker that reports to its hub over HTTP ([CONFIG.md](CONFIG.md#follow-the-hubs-version-upgrade-follow_hub)), a release only has to be put on the hub. Each such worker then does step 3 of the [upgrade order](#upgrade-order) by itself:

1. It learns the hub's version from the answer to its report. Only a newer hub counts: the target is the hub's exact release, never "latest", never a downgrade.
2. It waits until it is idle (no running, queued or open-session work). Busy, it looks again after 1, 2, 4 … up to 30 minutes.
3. It asks the hub for the **upgrade slot** in its report (`upgrade_to`). The hub gives the slot to one worker at a time and takes it back when that worker reports the new version, stops asking, or has not asked for 15 minutes. With `[hub] upgrade_hold = true` the hub gives no slot to anyone. The worker goes only on a live grant: its last report got through (no failures since), the answer is younger than the 15 minute lease, and a later answer gives the slot again. A grant remembered across failed reports or a hub restart never counts, so two workers never swap at once.
4. With the slot, the worker starts `atr upgrade <version> --follow-hub` outside its service (it restarts that service), writing to `follow-hub-upgrade.log` beside the state db. That process reads the release notes first: a line that starts with `LOCKSTEP` or `WORKERS-FIRST` (after list, quote or heading marks; a sentence that only mentions the word does not count) stops it (`held`; that version is not tried again, roll it out by hand). Then it swaps the binary with the usual backup, restarts the services and waits up to 3 minutes for the worker to answer `/health` with the new version.
5. If the new worker does not answer with it, the backup (old binary, configs and state dbs) goes back and the services restart, without the idle check `atr rollback` makes by hand: a build that failed its health check never stays installed because a task arrived meanwhile (such a task is interrupted and queued again, and one created on the new db is gone with it). The worker then waits 6 hours before it tries again. A restart the worker refuses because work arrived during the download puts only the old binary file back (the service never restarted, so no db is restored and the work is not interrupted) and defers the next try by 30 minutes. If the upgrade process itself goes quiet (no step for 20 minutes; every step moves that start), the worker gives the upgrade and the hub slot up, and the process stops before its next swap or restart (putting the binary back if it had swapped it); the worker marks the upgrade failed and, when the installed binary is not the one it runs, says to run `atr rollback` before the service restarts.
6. `upgrade_done` or `upgrade_failed` (host, target version, the failing line) goes once to Telegram, Slack, `[notify.tincan]` and the `[notify] command` hook, filtered by their `events` lists like any other event. An assistant that watches those channels can report it in the operator chat; it is never needed for the upgrade to happen.

Where to see it: `atr status` on the worker (`follow hub: hub runs 0.1.90; busy (1 running (app-12)), next check in 2 min`, `…; last upgrade done 0.1.90 at …`), `/status` `follow_hub`, and `atr doctor` (`follow hub`: a warning while a failed upgrade backs off or a release is held). On the hub, the log says `hub: upgrade slot given`. A hub older than this answers no `upgrade_slot`, so a following worker waits and says so.

### Per-PR watch

Per-PR watch ([HUB.md](HUB.md#per-pr-watch)) is off by default. To enable it for one repo first, add `pr_watch = true` and `owner = "<agent>"` under its `[[repo]]` in `hub.toml` (or set `[hub] pr_watch = true` for all hub repos and `pr_watch = false` on any repo to exclude). Remote workers also need `[hub] command_token_file` on the hub and `[hub_report] command_token_file` on each worker (the same shared key as chat commands) so the hub can queue same-branch fix tasks over `POST /worker/task`. Inspect live state without reading logs via `ATR_CONFIG=~/.config/atr/hub.toml atr hub cycles` or the **Pull request watch** section of the hub dashboard.

### Rehearse before a release

To try a version that is not released yet with the whole chain (a hub, workers on several real machines, placement, a hub restart in the middle of a task, a drained worker, a hub that is down), run the [pre-release hub rehearsal](runbooks/PRE-RELEASE-HUB-REHEARSAL.md). It uses temporary atr processes under `/tmp` on reserved ports, a fake GitHub and fake agents, and never touches the installed atr or its services. It ends with a GO / NO-GO list.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| A proof issue stays unclaimed with idle workers: `hub waiting: … no worker can take it (mhost: needs android, this worker has none; m1: needs android, this worker has none)` | No worker has that platform, so the Android (or iOS) lane has nowhere to go; the free slots do not help. The worker's own `/status` says `capabilities.android = false` (`curl <status_url> \| jq .capabilities`): it finds no `adb` on its `PATH` or under its `ANDROID_HOME` / `ANDROID_SDK_ROOT`, and a service has no shell profile. For `ios`, `xcrun simctl help` fails there. `needs android, which is not in this worker's capabilities` is the hub's own `[[worker]] capabilities` instead. Every reason is in [HUB.md](HUB.md#what-a-waiting-reason-says-per-worker). |
| Issue stays unclaimed, `… no free testing slot (0 of 2 free)` / `no free slot (0 of 2 free in total)` / `room for one proof lane only (…)` | A task cap of that worker is full (`[host] max_testing`, `max_coding`, `max_research`, `max_total`): the numbers are free and cap. It ends when a task there finishes; raise the cap on the worker when it is too small for the work (`atr config set host.max_testing <n>`). |
| Lane stays `assigned`, no task on the worker | Worker never saw the label. Wait for `ack_timeout`: the hub moves it. Else check the worker's `[[repo]] label` lists `atr:<name>,atr:<name>:ios,atr:<name>:android`, the label exists on GitHub, and `atr worker list` shows it reachable. |
| Issue stays unclaimed, `hub waiting: … (rhost: GitHub intake off)` / `does not watch atr:<name> on owner/repo` / `has no [[repo]] for owner/repo` / `not allowed for owner/repo coding: <names>` | No allowed worker can take it. The reason names each worker that may take the issue with why it cannot right now; the workers `[hub.allowed_workers]` keeps off the repo come last, in one `not allowed for … : <names>` part, and are never the cause. `atr status` on the hub prints the line; the hub dashboard (**Waiting**), `hub_placement` in the hub's `/status` and `hub: waiting` in its log have the same reason. Turn GitHub intake on on that worker, give its `[[repo]]` for that repo the label `atr:<name>` (plus `:ios`, `:android` for proofs), or fix `[hub.allowed_workers]`. The issue is claimed on the next poll. |
| A worker reports `android: false` (`atr worker list`, `curl <status_url> \| jq .capabilities`) on a host where `adb` works in a terminal | The service does not find `adb`: it has no shell profile, so no `ANDROID_HOME` and a short `PATH`. Run `atr doctor` on that worker and read the `android` and `android (service)` lines. An SDK at the default place (`~/Library/Android/sdk`, on Linux `~/Android/Sdk`) is found with nothing set (it was not up to 0.1.77); for another place put `ANDROID_HOME` into the worker's service file and run `atr service install` there ([CONFIG.md](CONFIG.md#android-sdk-android_home)). A running worker probes again every ten minutes, a restarted one at its first `/status`. |
| Lane keeps moving between workers | Both fail the ack: label missing in the repo or both workers' pollers are off. `/hub cycles` shows `no ack`. |
| Hub log `hub: skipping worker: its label does not exist in the GitHub repo`, or `hub waiting: … (rhost: label atr:rhost does not exist on owner/repo)`; `atr doctor` warns `hub labels <repo>` (hub) or `labels <repo>` (worker) | The worker's label is not defined in that GitHub repo, so the hub cannot hand it work there and skips it (an ack-timeout move goes to the next worker). Create the labels with the commands the doctor hint prints (`gh label create atr:rhost --repo owner/repo`, and `:ios` / `:android` for proofs); atr never creates labels. The next poll uses them. |
| A coding lane is `failed` with `passed with nothing delivered: …` | The task's run ended green and no work reached GitHub ([HUB.md](HUB.md#outcomes)). `… uncommitted files in the worktree`, `… unpushed commit and no pull request` or `no commit past <base> …`: the worker could not commit, push or open the pull request; on that worker the task is `needs_attention` and its worktree is kept. Fix the cause there (`gh` login for that repo, the remote, a commit that is refused; the worker's log has it) and `atr retry <key>`, or push and open the pull request by hand from that worktree. `… in the worktree (the task's output is reply)`: the worker's task only replies; it is `waiting` there with its edits uncommitted. `atr repair output <key>` on the worker (its `atr doctor` names such tasks as `coding output`), and check that the issue's class label is in the worker's `[github] coding_labels` (default `atr:code`) with `coding_output = "pr"`. Then put the intake label back for a new cycle. |
| "worker unreachable" final fail | `/status` was down for 3 polls and no other worker was healthy. Fix the worker (tailscale serve, service up), then re-apply the intake label. |
| Stuck cycle (issue never claims again) | Normally superseded automatically by label/`head_sha` changes or closed after `cycle_max_age`. To close immediately: `atr hub reset <owner/repo>#<n>` or Telegram `/hub reset <owner/repo> <issue>`, then re-apply the intake label. |
| `atr doctor` warns `hub report transport` on a worker, or `follow hub` says `hub_url is plain http to another host` | The worker's `[hub_report] hub_url` is `http://` to another host (#555). The worker still reports, but ignores the hub's cancels, drain and upgrade slot, and does not follow the hub's version. Point `hub_url` at the hub over `https://` (Tailscale Serve on the hub host), or, on a network that already encrypts between hosts, set `[hub_report] trust_plain_http = true`. |
| `atr doctor` warns `hub worker <name> transport` on the hub | That worker's `status_url` is `http://` to another host (#555): anyone on the path can change what it reports. Serve it over `https://` and use that URL. The hub still reads it. |
| `atr doctor` warns `follow hub` on a worker with `[upgrade] follow_hub` | `the upgrade to <v> failed at …: …`: the follow-the-hub upgrade failed and was rolled back; it tries again after 6 hours. The failing line says which step (`upgrade:`, `restart:`, `health check:`); the full output is in `follow-hub-upgrade.log` beside the state db. Fix the cause, then `atr upgrade <v>` on that host when it is idle (or wait). `<v> held: its release notes say LOCKSTEP`: roll that release out by hand. `atr status` says what the worker waits for (busy, the slot, `[hub] upgrade_hold`). |
| `atr doctor` warns `hub version` (worker) or `hub version <worker>` (hub) | That worker runs another atr release than the hub. `behind`: run `atr upgrade <hub version>` on the worker host when it is idle (the doctor hint names the version). `ahead`: the hub is the older one; upgrade the hub host. Two builds of the same release (another git sha) are not a mismatch. |
| `no heartbeat yet` or `heartbeat LATE` in `atr worker list` | That worker is not reporting. On the worker: `atr status` (`hub report: … FAILING (…)`) and `atr doctor` (`hub report`). `HTTP 404 unknown worker`: `[hub_report] worker` is not a `[[worker]]` name on the hub. `HTTP 404 … not a hub`: `hub_url` points at an atr without `[hub] enabled`, or at an older atr. `HTTP 403 host header denied`: the hub's name is not this machine's MagicDNS name and not in the hub's `allowed_hosts`. Connection refused: the hub is down or `hub_url` is wrong. Lanes are still followed by the `/status` poll meanwhile. |
| Worker `/status` not reachable from the hub | `curl <status_url>` from the hub host; 403 `host header denied` means the name is not in the worker's `allowed_hosts`. |
| Reassign did nothing | Only lanes the hub claimed (not observed ones) and not on the local worker move; `/hub reassign` replies "no assigned lane". |
| Drained worker still shows tasks | Intended: drain stops new lanes only. Cancel tasks on that host if you must stop them. |
| A proof lane is `not_proven` (end-wake `not_proven (ios not_proven)`) | The lane's agent did not end with `VERDICT: PASS` ([HUB.md](HUB.md#outcomes)). The lane's reason is its verdict line (`VERDICT: NOT PROVEN — …`), or `no verdict: the lane's final message has no VERDICT line`, or `no verdict: the worker reports none (…; upgrade it)` for a worker older than #362 (upgrade it). Read the task's result on the worker (`atr tasks <key>`), fix what kept it from proving the change, then comment on the issue or `atr retry <key>` there and re-label for a new cycle. |
| No end-wake | `[notify.tincan] enabled = true` is required; `atr doctor`. |
| No end-wake, and the cycle is gone from `atr hub cycles` | Intended when the issue or pull request was merged or closed: the hub drops the cycle and wakes nobody. The dashboard's **Behind the scenes** list says `no longer open on GitHub; the hub dropped it and woke nobody (merged)`. The worker's task is not touched; `atr cancel <key>` on that host if it should stop. |
| A task on a worker is `needs_attention` but the hub shows no cycle for it | Its issue or pull request is merged or closed on GitHub, so the hub does not follow it. After a reopen it is followed again within 10 minutes; to have the hub claim the issue, put the intake label back. |
| A new hub says nothing about a lane that was already on a worker | Intended. On a new `state_db` the hub records what each worker already shows as history (log: `hub: first read of this worker; …`) and follows a recorded task only once its status changes. To adopt the existing tasks, start the hub once with `--import-history` ([HUB.md](HUB.md#first-start-on-a-new-state-db)). |
| Hub does not start: `config has no [[provider]] entries; order must be set in TOML` | Every atr config needs at least one `[[provider]]`, the hub's too, even though a hub runs no tasks. Copy the `[[provider]]` tables from a worker config into the hub config. |
| A machine's card says `Down` | The hub could not read its `/status`. **Details** on the card shows the error. From the hub host: `curl <status_url>`. Check the worker service is running and `tailscale serve status` on the worker lists `/status`. |
| A worker answers 404 at `/` | Intended for a request from another machine or through Tailscale Serve: open the hub dashboard. The worker's own small page answers only `http://127.0.0.1:<port>/` on that machine ([HUB.md](HUB.md#the-workers-own-page)). 404 there too: `[dashboard] enabled = false` is set, or the atr is older than this page. |
| A worker answers 404 at `/machine` | Intended: the queue, usage and logs are on the hub dashboard. For this machine's full page set `[dashboard] worker_page = true` and open `http://127.0.0.1:<port>/machine` there. |
| A worker's own page never says `Draining` | The word comes from the hub's answer to the worker's report: the worker needs `[hub_report]`, and the hub must be this version or newer. It changes at the next heartbeat (default `30s`). |
| `/machine` answers 404 on the hub | It answers only on the hub host itself (`http://127.0.0.1:<port>/machine`), never through Tailscale Serve. |
| Hub page shows this machine's old page | The process is not a hub: `[hub] enabled = true` is missing, or it runs with `--role worker`. |
| No usage bars for a provider | That CLI reports no plan usage (listed under "No usage numbers for"), the worker runs an older atr, or `ATR_PLAN_USAGE=off` is set there. Numbers appear a few minutes after the first read. |
| `atr worker list` shows `config DRIFT: has <old> (hub <new>)` | The worker has not applied the hub's current lists. It clears by itself within the worker's `poll_interval`. If it stays, the line names why (`last pull failed: …`): run `atr config pull` on that worker; check `hub_url`, that the hub answers `curl <hub_url>/shared-config`, and that the hub name is in the hub's `allowed_hosts` when it is not a `.ts.net` name. |
| `config NOT FOLLOWING: keeps its own lists` | That worker has no `[shared_config] hub_url` (or runs an atr older than this feature). Set it and restart or SIGHUP the worker. |
| `GET …/shared-config: 404` on a worker | The hub does not serve: set `[shared_config] serve = true` in the **hub's** config. |
| Worker in sync but `no [[provider]] here for: spark` / `no [[repo]] checkout here for: …` | The lists are applied, but this host cannot run that provider or has no checkout. Add the provider (`atr providers add`) or the checkout (`atr repos add <owner/repo> --path …`) on that worker. |

## Shared config

One copy of the provider class lists and the repo list for every machine. The hub owns it; workers pull it. Off by default.

**What is shared** (taken from the hub's own config, nothing else is ever sent):

- class lists: every `[labels.<name>]` that has `providers`, with its `strict` and `priority` (`atr:code`, `atr:test`, …);
- repos: every enabled `[[repo]]` with a GitHub slug that the hub routes (`[hub] repos`, or all when that is empty): `name`, `github`, `notify_agent`, and the repo's `[hub.allowed_workers]` list when it has one;
- each `[[worker]]` name and label, so a worker knows its own labels (`atr:<name>`, `:ios`, `:android`).

**What stays on each machine:** slots (`[host]`), platforms, every path (`[[repo]] path`, worktrees), `[[provider]]` blocks (CLI, model, limits), tokens and all other settings. Tokens never leave their host.

### Turn it on

Hub config:

```toml
[shared_config]
serve = true          # publish this config's class lists and repo list at GET /shared-config
```

Each worker's config:

```toml
[shared_config]
hub_url = "https://hub.example.ts.net"   # the hub's atr (its listen address behind Tailscale Serve, or http://127.0.0.1:7421 on the same host)
worker = "m1"                            # this host's [[worker]] name on the hub
poll_interval = "60s"                    # default; minimum 1s
```

Restart (or SIGHUP) both. `GET /shared-config` is read-only JSON, served like `/status` (tailnet only, no token) and holds no secret. Keep the hub's `listen` on loopback: a worker on another host reaches it through Tailscale Serve on the hub host, the same way the hub reaches a worker's `/status` (for a hub on `127.0.0.1:7421` beside a worker that already uses port 443: `tailscale serve --bg --https=8443 http://127.0.0.1:7421`, then `hub_url = "https://<hub-host>.<tailnet>.ts.net:8443"`; see [REMOTE-ACCESS.md](REMOTE-ACCESS.md)).

### How it rolls out

1. Edit the lists **on the hub**: `atr config class set <label> <providers…> [--strict|--loose]`, `atr config class remove <label>`, `atr repos add|rm`, `atr config set repo.<name>.notify_agent <agent>`, or the same from Telegram (`/config class …`, `/config repo …`). Editing `[labels.<name>]` or `[[repo]]` in the hub's file by hand and sending SIGHUP works too.
2. The hub's **version** is a hash of the lists (12 hex characters); the same lists always give the same version. A revision number counts each change (`rev 7 a1b2c3d4e5f6`); the hub keeps it in its state db (`meta` keys `shared_config_version`, `shared_config_revision`, `shared_config_updated`).
3. Each worker asks the hub on start and every `poll_interval`. A new version is saved next to the worker's state db (`<state db name>.shared-config.json`) and the worker reloads its config. No restart.
4. A worker that restarts while the hub is down uses that saved copy.
5. The worker reports the version it applied in its `/status`. The hub compares: `atr worker list`, `atr status`, the [hub dashboard](#hub-dashboard) (the top line and a `Shared lists` line on that machine's card) and `/config shared` name every worker that differs.

### What a worker does with it

- Class lists replace the worker's own `[labels.<name>] providers`, `strict` and `priority`. Other keys of that label (`run_timeout`, `liveness_paths`, …) stay local. The worker's config file is not rewritten.
- A class list the worker has but the hub does not is kept and reported (`local-only class list: …`); remove it from the worker's file, or add it on the hub.
- A provider in a shared list that the worker has no `[[provider]]` for is skipped when a task starts, and reported (`no [[provider]] here for: spark`).
- A repo is matched by its GitHub slug. The worker takes `notify_agent` from the hub and, when `worker` is set, its own label list (`atr:m1,atr:m1:ios,atr:m1:android`), which replaces that `[[repo]] label`. Name and path stay local.
- A shared repo with no `[[repo]]` on the worker is reported (`no [[repo]] checkout here for: …`). The worker does not clone it; run `atr repos add <owner/repo> --path <dir>` there. A repo the hub keeps on other workers (`[hub.allowed_workers]`) is not reported on a worker that set `worker` and is not in that list. A local repo the hub does not list is kept and reported.
- Editing the lists on a worker is refused (`edit the lists on the hub`).

### Check it

```sh
atr config shared        # hub: version, lists, every worker's state. Worker: the copy it applied and what it cannot follow
atr worker list          # hub: `config in sync` / `config DRIFT: has <v> (hub <v>)` / `config NOT FOLLOWING` per worker
atr doctor               # `shared config` line on both sides; warnings for drift, a stale copy, or nothing pulled yet
atr config pull          # worker: pull now
curl -s <hub_url>/shared-config
```

| Key | Default | Meaning |
|---|---|---|
| `[shared_config] serve` | `false` | Hub: publish the lists at `/shared-config`. |
| `[shared_config] hub_url` | empty | Worker: base URL of the hub. Empty = keep local lists. Cannot be set together with `serve`. |
| `[shared_config] worker` | empty | Worker: its `[[worker]] name` on the hub. Empty = repo labels stay local. |
| `[shared_config] poll_interval` | `60s` | Worker: how often to ask the hub. |

## Hub database tables

SQLite `state_db` of the hub process:

| Table | Holds |
|---|---|
| `hub_lanes` | one row per `(repo, issue, lane)`: worker, label, state (`assigned`/`passed`/`failed`/`expired`/`not_proven`), `tries`, `misses`, task key, detail, `created` (claim time, reset on a move; the ack deadline starts here), `head_sha`, `labels_sig`, `route_reason` |
| `hub_wakes` | the one end-wake per issue: verdict, state (`pending`/`sent`/`gave_up`), attempts |
| `hub_notes` | one-shot dedupe markers (class-label release, multi-class comment) and, as kind `gh_closed`, when GitHub last said an issue was merged or closed (asked again after 10 minutes) |
| `hub_events` | lifecycle audit log (`ack_timeout_reassigned`, `ack_timeout_released`, `ack_prior_outcome`, `cycle_expired`, `cycle_superseded`, `cycle_reset`, `issue_closed`, `lane_moved`, `lane_reassigned`, `worker_not_allowed`) |
| `hub_baseline` | what each worker already showed the first time this hub read it: one marker row per worker, and one row per task with the status it had then. A recorded task is not adopted until its status changes |
| `hub_heartbeats` | one row per worker that has reported: when the last report arrived, its atr version and interval, running and queued counts, the heartbeat body, the last task report, and a report count |

## Not built yet

- **Per-worker or scoped keys.** One shared key gives every holder full trust ([Trust model](#trust-model-one-shared-key)). Keys per worker, or keys limited to some routes, need a design (key ids, how the hub maps a key to a worker, rotation, a fallback for configs with one key) and are not built.
- **Worker logs on the hub dashboard.** `/status` carries no log lines, so the page shows the hub's own log only. Read a worker's log on that machine with `atr logs`. A worker's pushed reports carry task keys and counts, no log lines.
- **Shared config.** Workers do not clone a repo the hub adds (they report the missing checkout), and the version reaches a worker by its own poll, not by a push.
- **Difficulty and routing on the main view.** The routing reason is under **Details** on a task row; there is no per-task override from the page (it is read-only).
