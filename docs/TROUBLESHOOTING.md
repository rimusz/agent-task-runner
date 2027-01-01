# Troubleshooting atr

Where to look when something is wrong, in the order to look. atr never prints
tokens; don't paste them into a terminal or chat to "check" them.

## 1. `atr doctor`

```bash
atr doctor            # one ok / warn / FAIL line per check, then "N problems"
atr doctor --json     # same, machine-readable
atr doctor --probe    # plus a live round trip through every enabled provider
atr doctor --probe --provider claude --probe-timeout 90s
```

`--probe` is opt-in because it spends two real model turns per provider. Turn 1
asks the CLI to remember a random code word; turn 2 resumes the same session and
asks for it back (the second prompt never contains the word). It runs in a
throwaway temp dir with the same argv atr uses for tasks, and never touches the
state DB (no tasks, runs, sessions, or usage rows). A turn that runs past
`--probe-timeout` (default 120s) is killed with its whole process group.

`ok` is fine. `warn` works but needs attention. `FAIL` means a feature is
broken. Each non-ok line prints a `fix:` hint.

| Check | warn means | FAIL means | Fix |
|---|---|---|---|
| `config` | — | config could not load | On a TTY, `atr` / `atr tui` / `atr ask` offer `atr init`. Otherwise run `atr init` (or `atr init --yes`), or fix the TOML error it prints |
| `config keys` | the file has keys this atr does not know (they are ignored); the line names each one and the nearest valid key | — | Fix the typo, delete the key, or upgrade atr if the key belongs to a newer version (normal after a rollback) |
| `state db`, `state db (hub)`, `state db (worker)` | the schema of the db could not be read | the db is at a newer schema than this atr knows: a newer atr wrote it, and this one refuses to open it (every command, and the service) | `atr upgrade`, or restore the db from before the newer atr ran: [State db from a newer atr](#state-db-from-a-newer-atr) |
| `timezone` | `[ui] timezone` or `display_timezone` is not a valid IANA name; clocks fall back to the host local zone | — | Set `[ui] timezone` (or `display_timezone`) to an IANA name such as `Asia/Dubai`, or `local` |
| `lessons` | lessons are on but the reflect provider (`[lessons] provider`, else the driver) is missing or disabled: only manual lessons get added | — | Set `[lessons] provider` to an enabled provider, or enable the driver |
| `compare` | `[verify]` is on but some repos have no verify commands: compare can't judge there and `atr add --compare` refuses | — | Set `[verify] commands` or a `[[verify.repo]]` entry with commands |
| `gh auth` | `gh auth status` fails in this shell but a token is in `shadow.env` | no `gh` login and no token | Use a token (below). A failed `gh auth status` over SSH on macOS is usually just the locked keychain. |
| `gh token` | token lacks Contents/Issues/PRs/Metadata | no token anywhere | Fine-grained PAT, see [GITHUB.md](GITHUB.md) |
| `github token api [owner]` (one per token) | token expires within 14 days, or api.github.com unreachable | 401 (revoked/expired), or no access to a watched repo, or no token | Make a new PAT, set `ATR_GH_TOKEN` in `~/.config/atr/shadow.env`, `atr service restart` |
| `ssh github` | no SSH key (fine for HTTPS remotes), or `unknown:` (see below) | — | Only needed for SSH remotes |
| `hub report` (a worker with `[hub_report]`) | the last report to the hub failed, or none got through in three heartbeat intervals | — | Check `[hub_report] hub_url` and `worker`, that the hub is up with `[hub] enabled`, and that it lists this host as a `[[worker]]`. The hub still follows this worker by polling `/status`. See [hub-and-workers.md](hub-and-workers.md#troubleshooting) |
| `hub report transport` (a worker with `[hub_report]`) | `hub_url` is plain `http://` to another host (#555) | — | The worker ignores the hub's cancels, drain and upgrade slot from it. Use an `https://` hub_url (Tailscale Serve), or set `[hub_report] trust_plain_http = true` on a network that already encrypts between hosts. See [CONFIG.md](CONFIG.md#hub-mode-hub-and-worker) |
| `hub worker <name> transport` (a hub) | that worker's `status_url` is plain `http://` to another host (#555) | — | Serve its `/status` over `https://` and use that URL; the hub still reads it meanwhile |
| `hub version` (a worker with `[hub_report]`) / `hub version <worker>` (a hub) | this atr and its hub run different releases (`behind` / `ahead of the hub`); quiet until the hub has answered with its version | — | `behind`: `atr upgrade <hub version>` on the worker host when it is idle. `ahead`: upgrade the hub. See [hub-and-workers.md](hub-and-workers.md#upgrade-order) |
| `follow hub` (a worker with `[upgrade] follow_hub`) | the last follow-the-hub upgrade failed and was rolled back (6 hour back-off), or the hub's release is held by its notes (`LOCKSTEP`, `WORKERS-FIRST`) | — | Read the failing line and `follow-hub-upgrade.log` beside the state db; `atr upgrade <version>` by hand when idle. See [hub-and-workers.md](hub-and-workers.md#follow-the-hubs-version) |
| `hub heartbeat <worker>` (a hub) | a worker that reported before has missed three heartbeat intervals | — | Is that worker's `atr serve` up, and can it reach the hub's URL? `atr status` on the worker prints `hub report: …` |
| `shadow token` | — | shadow on, no token | Any of `ATR_GH_TOKEN` / `ATR_SHADOW_GH_TOKEN` in `shadow.env` |
| `shadow.env mode` | group/other can read it | — | `chmod 600 ~/.config/atr/shadow.env` |
| `shared config`, `shared config drift` (only with `[shared_config]`) | worker: nothing pulled yet from the hub, the saved copy is old (the hub has not answered), or this host cannot follow part of the lists (no `[[provider]]` / no `[[repo]]` checkout for a shared entry, a local-only list). Hub: `serve` is on but `[hub]` is off | — | `atr config pull` on the worker prints why a pull fails; `atr config shared` lists what differs. See [hub-and-workers.md](hub-and-workers.md#shared-config) |
| `cli <name>` | `--version` failed or needs login | CLI path missing | Sign in to the CLI / check it runs; install it or set `cli`. `ok` lines just show path and version. |
| `expected_version` | — (info only) | — | Old config key, ignored since CLI version pins were removed; delete it from `[[provider]]` |
| `repo_path`, `listen`, `system_prompt` | — | path missing / port busy | Fix the path, or stop whatever holds the port |
| `host slots` | a hub with a `local = true` worker and no `[host]` task cap set (`ok` with the same text on a hub-only config and on any non-hub host) | — | `atr config set host.max_coding <n>`, and `host.max_testing`, `host.max_total`, `host.max_research`, `host.max_heavy` ([CONFIG.md](CONFIG.md#host-resource-gate)) |
| `labels <repo>` (a worker), `hub labels <repo>` (a hub) | a `[[repo]] label` (worker) or an enabled `[[worker]]` label (hub; lane labels only for its `capabilities`) is not defined in that GitHub repo, so no issue can carry it: the hub skips that worker for the repo (#369). `ok` when all exist, or when `gh label list` could not be read (`not looked up: …`) | — | Run the `gh label create … --repo owner/repo` commands the hint prints; atr never creates labels |
| `hub slots <worker>` | that remote worker reports no task caps, or its `/status` has no `host.slots` (older atr) | — | Set the same keys on that worker (not on the hub), or upgrade atr there |
| `telegram reachability` | 3+ failed polls | unreachable 15+ min | network/DNS/proxy to api.telegram.org |
| `telegram`, `telegram token`, `telegram chat` | config incomplete | token set but unusable / no chat | `atr telegram setup`, then `atr telegram test` |
| `telegram alerts` | `events` and `alerts = "failures"` have nothing in common, so no task alert can be sent (`ok` lines name what is delivered and what the `events` filter drops) | — | Add `failed`, `needs_attention`, `held` to `telegram.events`, or empty the list |
| `gc` | `[gc] daily` is not `HH:MM`, so no automatic gc runs (`ok` shows the time and the last day it ran, or `off`) | — | `atr config set gc.daily "03:00"` (or `"off"`) |
| `worktrees` | `worktree_root` holds more than `[gc] warn_size_gb` (default 20), or free space is below `[gc] min_free_gb`. The line shows pool slots and task worktrees with their size, the worktrees of finished tasks and the saved refs that are left, and the free space | — | `atr gc --dry-run`, then see [Disk: worktrees and pool slots](#disk-worktrees-and-pool-slots) |
| `telegram digest` | `daily_summary` is not `HH:MM` or `HH:MM <timezone>`, so no digest is sent (`ok` shows the time and the last day sent, or `off`) | — | `atr config set telegram.daily_summary "04:00 UTC"` |
| `tincan` | — | enabled but `tincan` binary missing | install Agent Tincan or set `notify.tincan.bin` |
| `tincan agent` | — | enabled but no `default_agent` / `notify_agent` | set `notify.tincan.default_agent` (e.g. `app-team`) |
| `tincan ping <agent>` | `failed`: the relay rejected or could not queue the ping (refused, unknown peer, unreachable relay, or non-zero exit). Note: a ping accepted/queued by the relay that has not ponged within the doctor budget (at least 20s, or `notify.tincan.timeout` if longer) reports `ok` (`slow`), not a warning | — | `tincan ping <agent>` by hand; check Agent Tincan login and relay reachability |
| `mcp token`, `mcp http` | — | MCP on but no token | create `~/.config/atr/mcp.token` (0600) |
| `slack` | `atr serve` has recorded no Slack state yet, or Socket Mode failed 3+ times in a row | a token is missing (in `shadow.env`, or in the running service's environment), Slack rejects the bot token, the two tokens are swapped, no allow-list and no alerts channel, or Socket Mode down 15+ min | `atr slack test`, then `atr service restart` (the service reads `shadow.env` only at start). See [6c. Slack](#6c-slack) |
| `atr on PATH` | `atr` not on PATH | — | re-run `install.sh` or add `~/.local/bin` to PATH |
| `android`, `android (service)` | `android`: no `adb` on `PATH` or in the Android SDK, on a host that watches an `atr:<name>:android` label (`ok` with the same text on any other host; `ok` lines name the `adb` that was found and where from). `android (service)`: your terminal finds `adb` and the installed worker service, with its own `PATH` and variables, would not, so the worker reports `android: false` | — | Install the SDK's platform-tools (Android Studio puts the SDK at `~/Library/Android/sdk`, on Linux `~/Android/Sdk`, and atr finds it there with nothing set). For an SDK somewhere else put `ANDROID_HOME` into the service file's environment and run `atr service install`. See [CONFIG.md](CONFIG.md#android-sdk-android_home) |
| `probe <name>` (`--probe` only) | replied, but the provider has no resume flag, so follow-ups start fresh | could not start, signed out / limit / error, timed out, no session id in the output, or the resumed turn did not recall the code word | Run the CLI by hand and sign in; a recall FAIL means follow-ups and retries lose context |

**A check says `unknown: … gave no answer within 15s`.** The command behind the
check (`gh auth status`, `ssh -T git@github.com`, `opencode auth list`) hung, for
example because its connection went dead across a laptop sleep. atr stopped it
and reports a `warn`, not a `FAIL`: nothing is known about the login. `atr serve`
keeps answering meanwhile, and the next doctor run checks again. If it stays,
check the network and run the command by hand.

### `cli cursor` version over SSH on macOS

Cursor (and some other CLIs) read the login keychain, which is locked in an SSH
session. Doctor can't run `--version` there, so it shows the version `atr serve`
recorded at startup in `~/.config/atr/cli-versions.json` (serve runs in the
desktop session, where the keychain is unlocked; the old `cli-pins.json` name is
still read):

- `<path> <version> (seen by service at …)` — fine.
- `version skipped over SSH (keychain locked); service session records it at start` —
  no record yet (serve not started since upgrade). Not a problem; it shows `ok`.

## 2. `atr status` and the dashboard

**`/` answers 404 or shows a different page than before.** What `/` serves
depends on the process: a hub shows one dashboard for every worker (this
machine's own page moved to `http://127.0.0.1:<port>/machine`, on the machine
itself only), and `atr serve --role worker` serves only its own small page, at
`http://127.0.0.1:<port>/` on the machine itself (404 from anywhere else, and
404 at `/machine`), plus `/status` for the hub.
See [hub-and-workers.md](hub-and-workers.md#who-serves-what).

`atr status` (or `--json`) shows providers, then tasks grouped as failing,
running, waiting, and done (finished rows show the last outcome or `idle`
for a parked session, never the stored `waiting` label). `--json` still
emits `status: "waiting"` for those rows. Plus a
`github auth:` line (`ok`, `warn`, `FAIL`) when GitHub intake or shadow is
on. That line is omitted when GitHub is not configured.

**A finished proof lane shows `proof_flaky`, `proof_failed` or `not_proven`.**
The run itself ended cleanly; its agent did not end with `VERDICT: PASS`
(`not_proven` also means it wrote no verdict line). Read the reason in
`tasks[].verdict_line` of `atr status --json`, or the whole answer from the
task's result link on the dashboard, fix what it names, then run the lane
again. See [HOW-IT-WORKS.md](HOW-IT-WORKS.md#a-proof-lane-is-pre-authorized).

The first line of `atr status` ends with `intake=on|paused  github=on|off|paused`.
`intake=` is only the pause switch (`atr pause` / `atr resume`). `github=` is the
label poller: `off` means GitHub intake is off in the config, and a second line
gives the setting, for example `github intake: off  ([github] enabled = false)`.
`atr add`, `atr submit`, HTTP and MCP still take tasks then; labelled issues are not picked
up. `atr status --json` and `/status` carry the same as
`github_intake` (`state`, `reason`), `atr doctor` has a `github intake` line,
and the dashboard header shows `GitHub intake off`. The serve log has one INFO
line each time the poller starts or stops, with the reason:

```
github poller started: [github] enabled = true; watching 2 repo(s) every 1m
github poller stopped: [github] enabled = false
github poller stopped: intake is paused (atr resume starts it again)
github poller started: intake resumed; [github] enabled = true; watching 2 repo(s) every 1m
```

A config reload (SIGHUP, `atr config set`) that turns GitHub intake off or on
logs its line right after `config reloaded`, and a poller that was turned on
polls at once instead of waiting one `poll_interval`. At start with GitHub
intake off the line reads `github poller not started: ...`. The dashboard
(`atr ui`, or your Tailscale Serve URL) shows a **red banner** when GitHub auth
is failing and an **amber banner** when the token expires within 14 days.
Both read `~/.config/atr/github-auth.json`, which the running service updates.
When GitHub is not configured, or is configured but has no auth check yet,
the dashboard omits GitHub entirely (no badge, banner, or row) and does **not**
mark overall health degraded for that. A real GitHub failure (configured and
erroring) still shows as red/amber.

The dashboard header shows `atr v<version> (<sha>)`, today's runs and success
rate, and a compact health strip: `GitHub ok` (only when GitHub is connected),
`Telegram ok`, `N CLIs ok` and
uptime, with details (token expiry, CLI versions) on hover. A badge expands to
show its problem only when it is amber or red (expiring token, missing CLI).
Repos, Running, Queued and Finished tables scroll inside the card after about
five rows; column headers stay visible. Repos lists watched repos (`direct`) and the shadow
repo (`shadow`), with the token env var NAME used. The Telegram assistant is
not a repo: it has its own line (`Telegram assistant: provider …, workspace …,
N chats / M runs in the last 24 hours, last activity …`), also in `atr status` and
`dashboard.json` / `status --json` under `telegram_assistant`; the top-level default repo is hidden while GitHub
intake is off. Finished rows link to `tasks/<key>/result` (from another device that link answers 401: it needs the bearer token, #555), show the finish
time as `HH:MM` (full date on hover) and `provider / model`. Telegram assistant
tasks (`tg<chat id>`) are left out of Finished (they are summarized on the
Telegram assistant line) but still count in Today and provider totals. Table headers, names, numbers
and times never wrap; only long text (prompt, result, usage, version, path,
progress) wraps at word boundaries, and wide tables scroll sideways on narrow
screens. Providers `last success` uses the same short time as Finished. Today shows
uncached input, cached and cache-write tokens separately so totals add up.
Providers show `-` for usage when the CLI reports none. Spark always shows
`-` and no plan line. Token savings shows a per-provider bar table for a single
day and the daily chart for longer periods. Filters (repo,
status, provider, time window) and column sorting are read-only.

Wrong provider planning or answering? `atr driver` shows the driver; see
[Choosing the driver provider and model](CONFIG.md#choosing-the-driver-provider-and-model).

**A verify command can't authenticate, but the same command works in your
shell.** Verify commands don't inherit `ATR_*` or GitHub token variables. List
the ones a check needs in `[verify] pass_env` (CONFIG.md).

**Hub sent no end-wake, and `atr hub cycles` no longer lists the issue.** Its issue or pull request was merged or closed on GitHub. The hub works only on open ones: it drops the cycle (one `issue_closed` event, shown on the hub dashboard under **Behind the scenes** as `no longer open on GitHub; the hub dropped it and woke nobody`), wakes nobody and leaves the labels alone. A task still on a worker for it is ignored by the hub, also when it is `needs_attention`; `atr cancel <key>` on that host if it should go. After a reopen, put the intake label back to have the hub claim it again. See [HUB.md](HUB.md#merged-and-closed-issues).

**Task is `needs_attention` and `why` says `more than one class label: a, b (one allowed)`.** The task's labels match two `[labels.<name>]` blocks that each have a provider list. atr does not start it. `atr add --labels`, `POST /tasks` and MCP `add_task` refuse the same set. Leave one class label (`atr:test` or `atr:code`, not both) and `atr retry <key>`. On a hub, an issue with more than one class or intake label is not claimed; the issue comment is `atr hub: more than one class label (...); keep exactly one` and the labels stay as they are.

**A the app team proof reruns every suite flow on every loop.** Pass `atr add --loop-flows customer.smoke,provider.smoke`, or put `loop-flows: customer.smoke,provider.smoke` in the brief. On a `app-repo` task labelled `proof` and/or `atr:test`, atr derives the touched set from the pull request diff when both are absent. An empty derivation loops the whole suite and records `loop-flows fallback: all suite flows (...)` on the task (`atr status --json` field `loop_flows_note`). Unknown tokens in an explicit list are rejected and the task is not created. A `proof` label on any other repo does not start this scope.

**`atr usage` shows agy at about 100% cache hit with 0 input.** Those are runs recorded by atr v0.1.60 through v0.1.92 (fixed in v0.1.93, #524). atr took agy's `input_tokens` to include the cache reads and subtracted them, which cut every run to 0 input, and on a resumed conversation it stored the conversation's running total instead of the run's tokens. The stored numbers cannot be repaired, so agy hit rates for periods on those releases stay overstated; runs after it count the run's own steps with the real uncached input. To compare, pick a window that starts after the upgrade (`atr usage --from <upgrade date> --to <today>`).

**agy stays on Gemini after the Gemini quota is full.** A Gemini limit cools that model only. The next run on the same agy provider uses the next `fallback_models` id (default `claude-sonnet-5-5-medium`, then `claude-opus-5-5-medium`; agy currently offers no OpenAI model) and starts a new conversation so `--model` applies. `atr status` shows the active model in the provider name, for example `agy [(gemini default)]` or `agy [claude-sonnet-5-5-medium]`. The provider cools, and the task fails over, only when every model in the list is cooling. Set `fallback_models = []` on that `[[provider]]` to keep the old whole-provider cooldown.

**agy run failed with `error: Individual quota reached … Resets in 1h27m34s.`** (#361) agy prints its plan quota on stderr only and exits 3. atr reads that line as a limit: agy cools until the stated reset (`atr status` shows `skip_new` and the reset time on the agy row, also for a task whose session is on agy, which is not resumed with `--conversation` while the reset holds), agy's `fallback_models` are not tried (they draw on the same plan), and the task fails over to the next provider of its class list with a fresh session and a handoff brief. When every provider the task may use is cooling it stays `queued` and `why` says `providers cooling: agy until Dec 8 17:09 UTC, …` (after `waiting on class …` for a strict list); it starts by itself when one is free. The serve log has `provider cooling; failing the task over` with the time.

**Task stays `queued` and `atr status` `why` says `waiting on class …` or `no provider left in class … (strict)`.** The task's label matches a `[labels.<name>]` with `strict = true`. atr will not use a provider outside that list. A listed provider is busy, cooling, or limited (`waiting on`), or every listed provider is disabled or missing its CLI (`no provider left`). `atr providers` and `atr doctor` show the list (`class atr:code (strict): claude > agy > grok > spark`). Doctor warns when a listed provider is disabled. Enable one, wait out the cooldown, or change the list with `atr config set labels.<name>.providers` / `.strict`. A non-strict list with nothing usable falls through to the global `[[provider]]` order instead of waiting.

**`atr status` on a hub prints `hub workers: unknown (atr serve does not answer on …)`.** The worker states and waiting reasons live in the memory of the running hub, and the command reads them from its `/status` at the config's `listen` address. Nothing answered there: the hub service is stopped (`atr doctor`, `atr service restart`), or the command read another config than the hub's (two services on one host: `ATR_CONFIG=~/.config/atr/hub.toml atr status`). The rest of the status is from the state db and is still right.

**Task stays `queued` and `why` says `waiting: heavy runs full (…)`, `waiting: CPU load …`, or `waiting for a testing slot: 1 of 1 in use by <task>` (also `coding`, `research`, or `testing or coding` for `max_total`).** The host is at a limit from `[host]`: heavy runs (`max_heavy`, counting live markers in `external_jobs_dir`), the load/memory gate, or a slot cap. The task starts by itself once there is room. For a slot cap the reason names the tasks that are in the slot; `atr tasks <key>` shows it as a `wait` line and the serve log has one INFO line when the wait starts, with the setting (`[host] max_testing = 1`). A slot cap counts tasks of one type on this host whatever provider runs them, so a provider with room does not help: wait for the named task, or raise the cap (`atr config set host.max_testing 2`). `/status` `host.heavy.external_names` lists the markers that count; a marker whose pid has exited stops counting on its own. In hub mode, an issue that stays unclaimed with `hub waiting: … no worker under limits (…)` in `atr status` means every allowed worker would go over its load or memory limits with that task; the reason names each worker. Tune `[hub.cost]`, `[hub.allowed_workers]`, or the workers' `[host]` limits ([HUB.md](HUB.md#compute-aware-placement)). The same line names a worker the hub will not use for that repo at all: `GitHub intake off`, `has no [[repo]] for owner/repo`, `does not watch atr:<name> on owner/repo` (that worker's poller would never pick the label up; fix its `[github]` / `[[repo]] label`) or `not allowed for owner/repo <class>` (`[hub.allowed_workers]`). See [HUB.md](HUB.md#which-worker-can-take-a-repo).

**`atr status` shows `total 3/3 (adaptive: held: …)` and an idle-looking host runs no more.** `[host] adaptive` is on and one of its thresholds is crossed: load per core at or over `adaptive_max_load`, available memory under `adaptive_min_available_pct`, memory pressure `warn`/`critical`, or available memory unknown. The reason after `held:` says which. atr admits nothing above `max_total` until the host is under them again; `max_total` itself still applies. If the host line says `adaptive is on but does nothing` in `atr doctor`, set `max_total` and a `max_total_adaptive` above it ([CONFIG.md](CONFIG.md#adaptive-admission-host-adaptive)).

**`atr status` used to show `11.5 of 48 GB free … 48% memory free`.** Two different measures. Now the host line shows one figure, available memory and its percent of the RAM (`24.0 of 48 GB available (50%)`), and the gates use the same figure; the macOS pressure tier stays as its own signal.

**`atr doctor` warns `host slots` or `hub slots <worker>`.** No `[host]` task cap is set on that host (`max_total`, `max_testing`, `max_coding`, `max_research`, `max_heavy` are all `0`), so only the load/memory gate limits how many tasks start, and a hub treats every slot on that worker as free. Set the caps on the host the line names (`host slots` is this host; `hub slots m1` is worker `m1`): `atr config set host.max_coding 3`, and the same for the other keys ([CONFIG.md](CONFIG.md#host-resource-gate)). No restart is needed. `atr worker list` then shows `slots testing 0/1, coding 0/3, research 0/3, total 0/3` instead of `slots: no caps set`.

**Task stays `queued` with a retry time.** A transient provider error
(overloaded, 429 without a parsed reset, 5xx, 408 / request timeout,
dropped stream) is waiting
out `[retry]` backoff. `atr status --json` shows `retry_reason` /
`retry_next_at`. `atr retry <key>` starts now. Turn the feature off with
`atr config set retry.enabled false`.

**`git worktree add failed` and git says the path is a missing but already registered worktree.** The checkout directory was removed while git still had it registered (often prunable). atr prunes worktrees in that repo and retries the add once. You do not need to run `git worktree prune` by hand. If it still fails, the path exists and is not a worktree atr can reuse, or another live task owns the slot.

**Task result says `interrupted by atr restart; resuming`.** Serve restarted
while the turn was in flight: launchd or systemd stopped and started the
worker (a reboot, a logout, a crash of atr, `atr service restart --force`).
On the stop atr ends the agent CLI of the running task with its child
processes; the worktree and what the agent wrote there stay. The task is queued again on the same
worktree/session; the next turn starts with a recovery note. The pool slot
stays reserved for that task until it runs. After a stop (SIGTERM from launchd
or systemd, Ctrl-C) `atr serve` queued the task itself before it exited, and
the log has `task interrupted by the stop of atr serve` for it; that can
happen any number of times and never ends the task as `failed`. After a death
of `atr serve` (SIGKILL, a crash, a power loss) the next start queues it, and
that resume **is** the one automatic re-queue: a second death in a row (or a
missing worktree) is `needs_attention` via `[selfheal]` (`selfheal: agent
process gone after one automatic re-queue`). Turn restart recovery off with
`atr config set restart.resume false`; self-heal still re-queues a dead
process once unless `selfheal.reap = false`. Details:
[CONFIG.md](CONFIG.md#serve-restart-recovery).

**A task was `failed` after a restart of the service (before #292).** A stop
that came in the first second of a turn could end the task as `failed` with a
`CLI run failed` line right after `shutdown signal received` in the log: the
stop killed the agent CLI and the task's own bookkeeping recorded that as a
failure before the process was gone. `atr retry <key>` starts such a task
again. An atr with #292 queues the task before it kills the CLI.

**Task stays `running` but nothing is happening.** `[selfheal]` reaps a
serve-owned run whose agent PID is gone (or that never started past
`stuck_timeout`, default 10m): first time it re-queues, second time
`needs_attention`. A live PID with output/heartbeat is never killed. Check
`atr selfheal status` and `~/.local/state/atr/health.json`. If you kill the
agent process while serve is still up, the supervisor finishes the run as
`failed`; that is not a self-heal reap (the reaper is for orphans after
serve died).

**Something looks stuck and you want to know what atr already did.** Run
`atr doctor --live`. It shows the last `[selfcheck]` sweep (every 10m by
default): stalled live runs it resumed once, held tasks it released after
their dependency recovered, hub lanes it asked to reassign, idle dirty slots
it cleaned (changes kept under `refs/atr/leftover/...`, `git show <ref>`),
and the problems it alerted on (provider cooldown/degraded, unreachable
worker, listener down, second stall). A `stale` sweep line means serve is
down or its loop stopped: `atr doctor | grep services`, `atr logs -f`
(there is no `atr service status`; [section 4](#4-service) has the `launchctl`
and `systemctl` lines). Alerts are
sent once per problem; set `[selfcheck] fix = false` to only alert.

**Task is `idle` (stored `waiting`) with a finished `summary.md` and looks stuck.** A sealed
summary (not writable, or marked `<!-- atr-sealed -->` / `sealed: true`)
is settled to `done`. Unsealed files stay `idle` (stored `waiting`).

**New or retried task goes `idle` with no session right after `atr add` / `atr retry`.**
Self-heal must not reclaim the pool slot that task is about to use (leftover
tree from a finished PASS on the same `.atr/wt/<provider>-n` is not a reason
to mark the new key idle). `[selfheal] slot_grace` (default `2m`) keeps the
slot after the last status change; if a slot is still cleaned under a
`waiting` task with no session, atr re-queues it. Check `atr selfheal status`
for a `cleanup slot` line on that key.

**Stale `m1-runner.lock` or old evidence dirs.** Self-heal removes only the
paths in `[selfheal] lock_files` (default `~/.local/state/m1-runner.lock`)
when the holding PID is dead **and** the file is older than `stuck_timeout`.
A live PID is kept. `prune_dirs` older than `artifact_age` are dropped.
It never touches a running task's worktree or atr's own pidfile. Health
transitions are appended to `~/.local/state/atr/health.log`.

**Runner lock stuck, or a dev server left on its port after the task ended.**
With or without a runner lock, a run that ends, fails, stalls or hits its cap
stops what its CLI started: every descendant seen while it ran and whatever
is left of the CLI's session, so a server a tool shell left in the background
is stopped too (#659; the log says `reaping leftover descendant processes`).
A process that put itself in a new session (`setsid`, a daemon) and was never
seen under the CLI is the one case atr cannot find.
`[host] runner_lock_path` is a separate mkdir lock (`owner`, `pid`, `started`,
`task_pid`, `metro_pids`, `metro_port`), not the `[selfheal] lock_files` pid
file above. atr does not create it. When a task finishes, fails, times out, is
cancelled, or is stall-killed, and when `atr serve` stops, atr stops the dev
server it attributed to that task (including one started outside the worktree
and later reparented to pid 1) and removes the lock directory if that task owns
it. `/status` shows `runner_lock` `held=false` and `stale=true` when the pid is
dead or the owner task is already terminal or gone, and that same pass removes
a stale directory so the next task is not blocked on the port. An empty
`runner_lock_path` does nothing. A lock that lists a live run's CLI pid (or one
of its children) is never reaped, even when `owner` is not a task key; look for
`runner lock held by an owner that is not a live task` once in the worker
log. atr rewrites `owner` to the task key when a listed pid is that run.
A foreign owner with a live pid that is not a run is reaped two hours after
`started`. The hub sends one Telegram message for that state.

**Two tasks checked out the same `.atr/wt/<provider>-<n>` folder.** Slots are
owned by task id. A live task keeps its slot; the next task gets
`<provider>-<n+1>` or stays queued until a slot is free. atr will not
`checkout` a worktree another live task owns. Restarting serve re-reserves
the slot for a task it resumes. A finished task left pointing at the folder
does not hold it, unless it is `waiting` / `needs_attention` with undelivered
work there (see below).

**A task stays `queued` and `why` is `waiting for a worktree slot: held by
<task> (<reason>)`.** A parked task (`idle` or `needs_attention`) whose pool
tree still has undelivered work (uncommitted edits, or commits not on any
remote or other local branch) keeps its slot so the next task cannot
`reset --hard` over it. `atr status`, `atr tasks`, the dashboard and
`atr doctor` (`worktree slots`) name the holder and what it holds, for example
`held by app-repo-359 (needs_attention, 27 uncommitted files)`. The log has
the same line once per change, not once per pass. `atr slots` lists every
owned slot.

A task blocked only by held slots runs on the next provider the normal rules
allow (the class list, then the global order; a strict list stays inside the
list). It waits when it is pinned to that provider with a model, when no other
provider is usable, or when the slots are owned by live tasks, which free them
on their own.

To free a held slot:

- Deliver the work: follow up so the task opens its PR, or push its branch.
  A clean tree, or one whose branch is pushed, is free on the next pass.
- `atr slots release <task>` frees it now and loses nothing. The uncommitted
  and unpushed work is saved as a commit under
  `refs/atr/leftover/<slot>-<unix-ts>` (the same ref slot reuse writes), and
  the task keeps its status, history and stored tree but no longer holds the
  slot. The files stay in the tree: the task's next turn prefers that
  directory and takes it back as it is (also with a detached HEAD) when no
  other task took the slot meanwhile; if one did, that task saves leftovers
  before its reset, the released task forgets the directory, and the work is
  in the ref (#364). The command prints the ref and how to inspect or restore
  it. A slot a live task is using is refused.
- Wait: past `[worktree] held_slot_release_after` (default `24h` after the
  task came to rest) atr releases it by itself the same way, work saved first
  (#364). `atr status` shows each held slot's age and when it is released
  (`held slot claude-0 (app): app-repo-359 needs_attention; held 26h 3m;
  auto-release due now`). With the setting `off`, `atr doctor` warns
  (`held slot age`) about a slot held longer than 24 hours. An idle TUI or
  assistant session's slot is released only with `[worktree]
  held_slot_idle_release` set (default off).
- `atr cancel <key>` also releases it (the next task saves any uncommitted
  leftovers before reusing the slot).
- Raising `max_parallel` for the provider adds slots.

Untracked tool caches such as `.boost/` do not hold a slot:
`[cache] slot_ignore_untracked` (default `.boost`, `.boostgraph`).

`worktree slots full; waiting` in the log is the same wait, seen only when a
slot was taken between the check and the start, or for a shadow task.

**`WARN ignoring unusable --model ... model=opus`.** The provider's `model` in
the config is an alias (`opus`, `sonnet`, `flash`) or not a model id for that
kind. atr passes only full ids, so that run gets no `--model` and the CLI uses
its own default. It is logged once per provider and model for each `atr serve`,
and `atr doctor` warns as `model <provider>`. Set a full id:
`atr providers model claude claude-opus-5-5`.

**GitHub coding issue finished green but sits `idle` with no PR.** It ran
with `reply` output, which posts nothing for a GitHub source. Coding labels
(`[github] coding_labels`, default `atr:code`, and `[hub] coding_labels` /
`coding_class_label`) now get `[github] coding_output` (default `pr`); other
labels keep `reply`. Add the label to `coding_labels` or set
`[labels.<name>] output = "pr"` (or `"branch"`). Tasks created before the change
keep their stored output; their work stays in the held slot until you deliver
or cancel it. Up to v0.1.76 a comment on the issue also turned a stored `pr`
into `reply` (#299): `atr status --json` shows `"output": "reply"` for such a
task, and `atr doctor` names every such task in its `coding output` line
(#301). Repair one with `atr repair output <key>`: it stores the output the
task's labels give (`[github] coding_output`, default `pr`; `--output` picks
another) and, when the task is `waiting`, `needs_attention` or `failed`,
queues one turn that delivers what is in the worktree (commit, push, pull
request, with the delivery check above).

**Task is `needs_attention` and `why` starts with `passed with nothing
delivered`.** The run ended green, but atr could not put the work on GitHub:
after its own commit, push and `gh pr create` there is no pushed commit and no
pull request for the task's branch, or files are still uncommitted. The rest
of the line says what is missing. The worktree is kept; `atr tasks <key>`
shows its path, and the log has the cause one line earlier (`commit before
push: …`, `git push failed`, `open pr: gh pr create failed: …`). Fix the cause
(the `gh` login or token of that repo, the remote, a commit hook or signing
setup that refuses the commit) and `atr retry <key>`: the next green turn
delivers again. Or deliver by hand from that worktree (`git push -u origin
HEAD`, `gh pr create`). On a hub the lane is `failed` with the same line, and
the end-wake says `failed`. When a hub lane says `… in the worktree (the
task's output is reply)`, the worker's task only replies and is `waiting`
there with its edits uncommitted: see the entry above.

**Task is `held`.** It declared `after:` and a dependency failed, was
cancelled, or is gone. Status / notify show `hold_reason`. Fix or retry the
dependency, then `atr retry <key>` (clears the hold and the `after` list).
A new message on the held task also unblocks it unless you pass a new
`after`.

**Queued work is not starting and status says `host: … waiting`.** CPU load
or free memory is past `[host]` (`max_load` 0.85 per core, `min_memory_mb`
512). Wait, raise the limits, or `atr config set host.enabled false`.
On macOS before v0.1.40 the memory reading could stick at `0 MiB free`
while `memory_pressure` showed plenty free (sysinfo subtracted compressed
pages); upgrade, or set `host.min_memory_mb = 0` to skip only the memory
check. `memory unknown` means the sample failed; the memory check then
does not block.
Starts are one-at-a-time with `host.settle` (30s) while the gate is on.

**CLI was quiet while tests still ran, and atr stalled / reset the worktree.**
Heartbeat now counts descendant CPU/IO and worktree file activity as
liveness, so a detached test driver should not trip the stall. A same-session
stall retry also reuses the worktree (including detached HEAD). Raise
`[[provider]] heartbeat_timeout` / `[provider.health] heartbeat_timeout` if
the work is legitimately silent for longer than that window.

**Telegram said `stalled … (CLI hang / heartbeat)` but the CLI was still
working, then overflowed to another provider.** That was a run wall-clock
cap (`[[provider]] run_timeout`, default `90m`) mislabeled as a stall. Cap
hits now send `cap reached <task> provider=<p> after <dur>, …` and never
cool the provider as a usage `limit`. A task that pinned a provider stays
on it (`needs_attention` when same-session resumes are exhausted) unless
`overflow_on_cap` is true. Raise the cap for long proofs:

```toml
[labels.proof]
run_timeout = "3h"
stall_resumes = 4
```

Or `atr add --labels proof --run-timeout 3h --stall-resumes 4`. Real
heartbeat hangs still use the stall message.

**Task failed with `task timeout`.** The task passed `task_timeout` (default
`4h`, counted from the first run of the current attempt). `atr tasks <key>`
shows a last run with outcome `task_timeout`. `atr retry <key>` (or a new
message on the finished task) starts a new attempt with a fresh clock and
re-queues the last consumed prompt so the in-process scheduler can dispatch.
Raise `task_timeout` if the work is legitimately long
(simulator matrices), or split the task. With `[lessons]` on, record what went
wrong with `atr lessons add --repo R "…"` so the next task in that repo starts
with it.

## 3. Logs

| OS | Where |
|---|---|
| macOS | `~/Library/Logs/atr/atr.log` (`[log] path`), startup errors in `~/Library/Logs/atr.boot.err`. The hub service: `atr-hub.log` beside it, and `~/Library/Logs/atr.hub.boot.err`. The `.boot.err` files are the service's stderr: after a start they also get a copy of each log line. atr cuts each at 1 MiB and keeps the last part as `<file>.1`; a start error from before the last cut is in the `.1` file. `atr doctor` shows their size as `boot log` and warns over 2 MiB ([CONFIG.md](CONFIG.md#service-stderr-file)) |
| Linux | `journalctl --user -u atr -f`, plus `[log] path` (default `~/.local/share/atr/atr.log`) |
| Both | `atr logs -f` follows `[log] path` |
| TUI | Tracing never writes to the TUI (composer / transcript). Follow `[log] path`. |

Search for `ERROR`, `GitHub auth failure`, `github poll failed`, `telegram`.

Every line about one task's run carries `task=<key>`, so one task's lines can be pulled out of a log that several tasks write at once: `grep 'task=app-repo-40-ios' ~/Library/Logs/atr/atr.log`. The line written when a CLI is started (`starting CLI task=... slot="testing" provider=... program=... args=[...] worktree=...`) also names the host slot class the task counts against (`testing`, `coding`, `research`, or `exempt`) and the worktree it runs in.

`WARN command timed out; killed, its output is dropped command=git fetch (+2 args)` and `WARN command exited but a process it left running holds its output pipe; returning what was written so far command=...` come from the short helper commands atr runs with a timeout (`ps`, `lsof`, `git`, `gh`, a CLI's `--version`). The first means the command was still running at its timeout and was killed. The second means the command finished but something it started is still running with its output open: atr used what was written and went on. `command=` is the program and its first argument only.

## 4. Service

```bash
# macOS
launchctl print gui/$(id -u)/dev.atr.serve | head -30   # worker: state, pid, last exit
launchctl print gui/$(id -u)/dev.atr.hub | head -30     # hub
# Linux
systemctl --user status atr atr-hub
# Both
atr doctor | grep services      # what is installed, and in which role
atr service restart             # worker first, hub last
```

`atr service restart` (and `atr upgrade`, `atr service install`) answers
`worker is not idle: 1 running (…), 1 queued (…)` and restarts nothing while
the worker has running, queued or open-session work: a restart would interrupt
it, and a queued task would start the moment the service came back. Wait, or
pass `--force` to interrupt it. `atr service restart --only hub` restarts just
the hub, which runs no tasks. A `running` or `queued` row left by a service
that is not listening does not hold the restart.

On macOS the LaunchAgents live in the user's desktop session, so CLIs can use
the login keychain: the user must be logged in at the desktop (automatic login
on a Mac with no screen). `atr service install`, `atr service restart` and
`atr upgrade` can be run over SSH, because they load the service into that
desktop session by name. What does not work over SSH is `atr serve` typed into
the SSH shell, and a CLI's first sign-in. Details:
[Headless Mac over SSH](runbooks/HUB-MIGRATION.md#headless-mac-over-ssh). On
headless Linux run `sudo loginctl enable-linger "$USER"` once.

**Nothing of atr runs after a reboot of a Mac (`atr doctor` warns
`desktop login`).** The LaunchAgents load only in the desktop (Aqua) session,
and after a reboot there is none until the user logs in at the desktop; an SSH
login does not count. Check automatic login:

```bash
defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser
```

It prints the user name when it is on, and an error with exit 1 when it is
off. Turn it on for the user that runs atr (System Settings, Users & Groups;
not offered with FileVault on), or log in once through Screen Sharing after
each reboot. See [Headless Mac](INSTALL.md#headless-mac).

**A service file is from an older atr.** `atr service upgrade` writes the
installed plists or units again as the installed atr writes them and reloads
the ones that changed, the worker first (only when idle) and the hub last. It
keeps each service's role and config, keeps the old file as `<file>.bak` and
saves the state dbs first. `atr service upgrade --dry-run` shows what it would
do. `atr service uninstall` removes the `.bak` copies with the services.

## 5. GitHub token

atr runs every GitHub call (issue poller, shadow, doctor) with **one token from
the environment**, passed to `gh` as `GH_TOKEN`. It never depends on
`gh auth login`. Order: `ATR_GH_TOKEN`, `[shadow] gh_token_env` (default
`ATR_SHADOW_GH_TOKEN`), `GH_TOKEN`, `GITHUB_TOKEN`; process env first, then
`~/.config/atr/shadow.env`. Setup: [GITHUB.md](GITHUB.md#one-token-for-atr).

Repos from several owners use **per-owner tokens** (`[github.tokens]`, managed
with `atr github token set|list|remove`); see
[GITHUB.md](GITHUB.md#per-owner-tokens). `atr github token list` shows each
owner's env var, ok/warn/fail and days left without printing values.

| Symptom | Meaning | Fix |
|---|---|---|
| Telegram/hook "GitHub auth failing" | GitHub returned 401 (or 403 that isn't a rate limit). Intake is stalled. Repeats every 6h until fixed, then "recovered". | New fine-grained PAT → `ATR_GH_TOKEN` in `shadow.env` → `atr service restart` → `atr doctor` |
| "GitHub token expires in N day(s)" | From the `Github-Authentication-Token-Expiration` header; daily within 14 days | Rotate before it expires |
| `gh auth status` says "failed to log in" over SSH | macOS keychain is locked in SSH sessions. **False alarm** — atr doesn't use the `gh` login. | Check `atr doctor` → `github token api` instead |
| `no access: owner/repo=404` | PAT not granted that repo, or the repo belongs to another owner (fine-grained PATs are single-owner) | Add the repo to the token, or add a per-owner token: `atr github token set <owner>` |
| One owner failing, others fine | Tokens are per owner (`[github.tokens]`); each has its own alert, banner and doctor line | `atr github token list`, then `atr github token set <owner>` |

## 6. Telegram

- `atr doctor` → `telegram*` lines; `atr telegram setup` redoes token + chat id; `atr telegram test` sends a test message.
- No alerts arriving: `[telegram] enabled = true` and `allowed_chat_ids` set;
  first id is the owner chat that gets alerts. Logs show `telegram notify failed`.
  If `events` is set, only those task kinds are sent (`failed`,
  `needs_attention`, `stalled`, …). Token-expiry, health, daily summary and
  command replies are never filtered.
- No morning digest, or success pings still arrive: `atr doctor` →
  `telegram digest` and `telegram alerts`. `off (daily_summary is empty)`
  means the digest is not scheduled; a warning means the time does not parse.
  `all: every task event` means `alerts = "failures"` is not set. Set them
  with `atr config set telegram.daily_summary "04:00 UTC"` and
  `atr config set telegram.alerts failures` ([CONFIG.md](CONFIG.md#telegram)).
  `atr logs` shows `telegram daily digest: sending` once a day.
- Groups / channels silent: the bot only accepts private chats. A group that
  happens to share an allowed id is dropped (debug log).
- Free text not answered: `[telegram.assistant] enabled = true`.
- Assistant roster (`[[telegram.bot]]`, optional): `atr serve` refuses to
  load a config where two bots share a name, a Telegram chat, a Slack entry or
  a token source; the error names both bots. A bot's chat answered by the
  wrong persona: that chat id is in no `telegram_chats` list (it falls back to
  the single assistant). A bot with its own token stays silent: its
  `token_env` is not in `shadow.env`, and `atr logs` says `roster bot has
  token_env/token_file set but no token is there`. Messages from that chat to
  the shared bot are skipped on purpose (one bot per chat;
  [CONFIG.md](CONFIG.md#assistant-roster)). `/items` misses an item, or
  `/item 3` says `no item #3`: the item belongs to another bot (or to the
  default assistant, as every item from before the roster does); ask in a chat
  of that bot. `items: no chat of the item's bot to tell` in `atr logs`: that
  bot is gone from the config or has no chat a question may go to.
  `/automations` misses a reminder, or `/automation 3` says `no automation
  #3`: it belongs to another bot (or to the default assistant); ask in a chat
  of that bot. A reminder of a bot removed from the config is not sent until
  a bot of that name is back. `automations: no chat of its bot to tell` in
  `atr logs`: its chat moved to another bot and its own bot has no chat a
  notice may go to.
- Messages between roster bots ([CONFIG.md](CONFIG.md#messages-between-bots)):
  `🛑 Thread #<n> between assistants reached …` means the thread hit
  `max_hops` or `max_messages` and is stopped for good. Write to either bot to
  start a new one. Raising a limit under `[telegram.bot_messages]` gives new
  threads more room; it does not open a stopped one. `✉️ Not sent: …` says why:
  no such bot in the roster, the bot itself, a stopped thread, a message
  of another thread than the one the turn handles, or `has no chat
  to read it in` (its front end is off here, or owners are listed and none of
  its chats is an owner's; an owner's Slack DM counts once the owner has
  written there). `reads it later` means the other bot is busy or over its
  daily budget; it gets the message when it is free. A bot that never writes
  to another: the roster has one bot, or `enabled = false`.
- A roster bot answers `⛔ Not done: <bot> may not …`: its `escalation` rule
  for that class is `deny`; do it yourself or change the rule. A bot with
  `start_task = "allow"` still shows a Confirm card: the chat is not an
  owner's (`[[telegram.agent.owner]]`), or the command went to a hub worker.
  `atr serve` refuses a config with an unknown escalation class or value and
  names the bot ([CONFIG.md](CONFIG.md#escalation-rules)).

- A roster bot answers `⛔ <name> has used its daily budget: …`: it reached
  a `daily_turns`, `daily_tokens` or `daily_tasks` limit of its
  `[[telegram.bot]]` entry. It takes work again after midnight in the display
  time zone (`[ui] timezone`). To lift it today, raise or remove the limit in
  the config (a running atr reloads it). `dashboard.json` `roster_budgets`
  shows each bot's usage; the owner got an alert at 80% and at 100%
  ([CONFIG.md](CONFIG.md#per-bot-daily-budgets)). A bot whose provider
  reports no usage never reaches a token limit.
- `/roster` answers 404 or the dashboard has no **Assistants** link: that
  process has no `[[telegram.bot]]` in its config. On a split host the page is
  on the service that runs the bots; when that is the worker, set `[dashboard]
  worker_page = true` and open `http://127.0.0.1:<port>/roster` on that machine
  ([CONFIG.md](CONFIG.md#roster-page)); the worker's small page at `/` never
  has the link, its `/machine` page does. Reload an open dashboard after adding
  the first bot. No "Messages between assistants" part: the roster has one bot,
  or `[telegram.bot_messages] enabled = false`.
- Bot silent, and `atr logs` shows `another atr process on this host already
  receives for this bot token`: the same token is turned on in two configs
  (on a host with a hub service, usually `config.toml` and `hub.toml`). Only
  the first process to start polls. `atr doctor` fails its `chat bot` line.
  `atr service move-bot hub` (or `worker`) turns it off in the other file;
  by hand, set `[telegram] enabled = false` (or `[slack] enabled = false`) in
  one of them and restart it. `getUpdates status
  409` with `Another process polls this bot token` is the same on two hosts,
  or a webhook on the token.
- Task alerts missing after the bot moved to `hub.toml`: `atr status` on the
  worker should say `task alerts: sent by the hub's chat bot`. If not, the
  worker still has `[telegram]` or `[slack] enabled = true`, does not report
  over HTTP (`[hub_report] hub_url`), or its hub is older; it then sends its
  own cards, and with `[slack] enabled = false` none to Slack. `atr logs` on
  the worker shows `task alert left to the hub's chat bot` per card, and on
  the hub `hub: worker task alert sent to chat`; a card the hub did not take
  in 10 minutes is sent by the worker (`the hub did not take a task alert in
  time`).
- The bot answers `This bot runs in the hub service, which runs no tasks`:
  the bot is on in `hub.toml` of a process that runs no hub (`[hub] enabled`
  is off there). With the hub on, task commands go to a worker with the key
  set ([hub-and-workers.md](hub-and-workers.md#task-commands-through-the-hub)),
  and chat with the assistant, its commands and `/watch` to the assistant's
  worker ([hub-and-workers.md](hub-and-workers.md#the-assistant-through-the-hub)).
- After `atr service move-bot hub`, task commands, chat and `/watch` answer
  `… Set [hub] command_token_file on the hub and [hub_report]
  command_token_file on worker <name> …`, and `atr doctor` warns `chat bot
  key`: the hub's bot hands those to the workers with one key, which the
  move does not write. Name one key file in both settings
  ([runbook](runbooks/HUB-MIGRATION.md#move-the-chat-bot-to-the-hub-service)).
  `/hosts`, `/drain` and the alert cards work without it.
- `/tasks`, `/repos` or another listing from the hub's bot ends with `No
  answer to <command> from:` and a line per worker: that worker is down
  (`not reachable`), runs an older atr (`does not take <command> from the
  hub`: upgrade it), has another key, or its `https://` certificate is not
  trusted (`did not show a certificate this hub trusts`: the name in
  `status_url` must be on the certificate). The other workers' parts are
  complete. `/enable <provider>` answering `which worker?`: the hub has more
  than one worker; send `/enable <worker>/<provider>`
  ([hub-and-workers.md](hub-and-workers.md#listings-and-provider-switches-through-the-hub)).
- Chat from the hub's bot answers `no worker that can run the assistant is
  reachable`, `the assistant runs on worker <name> ([hub] assistant_worker):
  … not reachable`, or `Assistant is off. … (assistant on worker <name>)`:
  the assistant runs on a worker. Start that worker,
  pick another with `[hub] assistant_worker`, or turn
  `[telegram.assistant] enabled` on in that worker's `config.toml`. Or let the
  hub run it itself: `[hub] assistant_worker = "local"` with
  `[telegram.assistant]` on and its providers in `hub.toml` (#549; `atr doctor`
  on `hub.toml` shows a `hub assistant` line,
  [hub-and-workers.md](hub-and-workers.md#the-assistant-in-the-hub-service)).
  With that set, `Assistant is off.` without a worker name means
  `[telegram.assistant] enabled` is off in `hub.toml`. An answer
  that never arrives: `atr logs` on the worker shows `chat reply left to the
  hub's chat bot`, and on the hub `hub: worker chat reply sent to chat`.
- The hub's "thinking" message stays on `⏳ queued on worker <name>: <why>`
  (#525): that worker's host gate holds the turn (its load, memory or
  cooldown). With `[hub] assistant_hosts` set, a turn moves after
  `assistant_move_after` (default `60s`) only when another worker is not
  busy; `atr logs` on the hub shows `hub: moved a queued assistant turn`, or
  `the assistant turn stays where it is` when the worker had started it or
  runs an older atr. Without `assistant_hosts` the hub keeps one worker:
  set it, or pin a lighter one with `[hub] assistant_worker`
  ([hub-and-workers.md](hub-and-workers.md#chat-turns-on-the-least-loaded-worker)).
- The chat answered only `success` (#400, before this fix): the CLI exited 0
  with no answer text, typically grok `--resume` of a session idle for days
  whose prompt prefix had changed. Now such a run is `empty_reply`: atr
  retries on a fresh session, then the next provider, and only then says
  `assistant gave an empty answer`. `atr logs` shows `assistant run ended
  without an answer` and, for an old session, `assistant session is stale`.
  Send `/new` to drop the chat session by hand; lower
  `[telegram.assistant] session_max_idle` to start fresh sooner.
- `Not run: not a read-only diagnosis command: …`: the assistant asked for
  something `ATR: /diag` does not run (a change, or an unknown flag). Ask
  it for the action instead; actions come as Confirm cards. `Stopped after
  2 rounds of checks`: the assistant kept asking for more output; ask again
  to continue. `atr logs` shows each run as `assistant diagnosis` with the
  command.
- Shared brain not in the answers: `/brain` shows the source, commit, last
  pull and last error (`not cloned yet` until the first pull; the first
  turn after a start triggers it). `shared brain pull failed` in `atr logs`:
  check that this host can `git clone` the source without a prompt (SSH key
  or credential helper). `/brain note` says `not saved`: the push was
  refused (no write access, branch protected); the local copy was reset.
- Watch is on but says nothing: `/watch` shows where messages go and the
  quiet hours; one message per task per hour; chat sessions and shadow runs
  are never supervised. Too much: `/watch off`, or set `quiet_hours`. A
  task retried by itself once: `auto_actions` has `retry_flake` and the
  failure looked like an infrastructure flake; set `auto_actions = []` to stop.
- The assistant does not know a newer setting: the docs it reads are the
  ones built into this atr binary (`knowledge/` in its worktree); upgrade
  atr to refresh them.
- `grok hit a usage limit; trying again…` and no answer yet: every provider
  the chat may use is cooling or busy, so the turn waits for the first to
  come back. `atr status` shows the cooldowns.
- `@nope …` or `/assistant nope` / `/add --provider nope`: the name must be
  a configured `[[provider]]`. Unknown `--model`, `--agent`, or other flags
  fail fast with a usage reply and do not queue.
- `--agent` on cursor, codex, or spark: rejected (only grok and claude
  accept `--agent`).
- Typed `/add` or an assistant-proposed `/add` but nothing queued: every
  queue path waits for **Confirm** from an allowed private chat and user.
  Cancel or a stale button (10 minutes or after a restart) is a no-op.
  Plain Q&A and `@provider` questions do not need Confirm.
- `/add host` folder missing: atr creates `telegram.host_dir` (default
  `~/atr-ops`; `mini_dir` still works as an alias). It is a plain
  directory, not a git worktree. `/add mhost …` is a repo named `mhost` if
  you have one, otherwise prompt text.
- `/add —provider …` from iPhone: Smart Punctuation em/en dashes are
  treated as `--`. If the prompt still contains a dash, the flags were
  after the first non-flag word.
- `/remember` replies `not saved: that looks like a secret`: the text
  contained a token, key, or password shape. It was not written. Rephrase
  without the secret.
- Doctor `telegram agent` warns `chmod 700`: the memory directory exists
  and is not mode 0700. `chmod 700` that directory (files should be 0600).
  The repo has no remote; do not push it.
- `/swarm` says the worker cache is older than 5 minutes: the hub has not
  polled `/status` recently. The bot does not make a new remote call for
  the chat turn. Wait for the hub poll.
- `/label` says issue labels are off: `[telegram.agent] allow_issue_labels`
  is false (the default). A non-hub host, a repo that is not a hub repo, a
  label that is not an intake label, or an issue that already has another
  class or intake label is refused before `gh issue edit`.
- Agent still ran `rm -rf` / force-push: deny rules are best-effort (grok
  `--deny`, claude `--disallowedTools`, codex workspace-write). cursor-agent
  and spark have no deny flag. Optional `[telegram.deny] wrapper = true`
  installs PATH shims. GitHub branch protection is the hard backstop.
- There is no `/sh`. Telegram never execs a shell command you type.
- Token-looking text in `/status`, `/config`, assistant replies or
  notifies is redacted (`ghp_`/`github_pat_`, long `sk-` keys, Telegram
  bot tokens, `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=`, Bearer). Ordinary
  lines such as `listen=127.0.0.1:9` stay intact.
- Assistant timed out / "⏳ <name> is thinking…" never finished: that chat's
  `tg<chat>` run failed only. The provider is **not** marked degraded
  (other grok/claude tasks keep running). Send the message again.
- `telegram reachability` / `telegram:` status line / dashboard banner:
  `warn` = 3+ getUpdates failures in a row; `FAIL` = unreachable 15+ min
  (the `[notify]` hook got `telegram_unreachable`). Check the host's network,
  DNS, proxy or VPN path to `api.telegram.org`. Single timeouts are normal and
  only logged at debug. State file: `~/.config/atr/telegram-health.json`.
- From the chat: `/doctor` (warn/FAIL only), `/tokens` (GitHub token state, no
  values), `/status` (today, UTC; includes **Other hosts** on a hub, showing
  `unreachable` if a worker misses the 3s `/status` check), `/tasks` (paged).
  Alerts have a **Run doctor** button.
- Task stopped with "Waiting for your OK: the agent changed existing tests"
  (`tests_modified`): inspect the changed test files with `/diff <key>`, then
  run `/approve <key>` (Confirm-gated) to keep those test edits, skip
  `protect_tests` for that task, and re-run, or `/cancel <key>` to discard.
- Too many Telegram pings: set `[telegram] alerts = "failures"` to receive only
  `failed`, `needs_attention`, `held`, and cap-exhausted alerts, and optionally
  `daily_summary = "04:00 UTC"` for a morning digest.
- Commands missing from the `/` menu: atr registers them with setMyCommands at
  start; restart atr (`atr service restart`) and reopen the chat.
- Very long replies arrive as `reply.md` (more than 4 message parts).

## 6b. Terminal TUI

- A bare `atr` / `atr tui` is the interactive chat TUI. `atr ask "prompt"` is one-shot / CI (no alternate screen). Both run the engine in-process and do **not** need `atr serve`. Without a TTY, `atr tui` uses line mode.
- Timestamped `INFO queued follow-up` lines must not appear on the composer. Those go to `[log] path`. User turns are prefixed `>` with a local clock; replies have no role chip. Plain English is a provider turn. A dead CLI whose run `ended`/`outcome` is still NULL is reclaimed so the next message can run; the assistant bubble is the **latest** run only (never an older `tasks.result_text`). Mouse is not captured — use the terminal’s selection to copy.
- Slash: `/provider` `/model` `/effort` `/context` `/repo` `/new` `/quit` `/status` `/help` `/cli` are atr-local. `/model` changes atr's session model for the **current** provider only (never sent as Claude/Cursor chat; the TUI picker is an overlay, not a transcript dump). `/effort` and `/context` set per-provider spawn knobs (next argv only). Empty `/effort` opens the list when that kind has real effort flags; otherwise the note. Bare `/context` always opens the shared size catalog; apply is claude `--autocompact` / cursor model brackets only — grok/codex get an honesty note, not a skipped picker. Switching `/provider` restores that provider's last session model. The under-input strip shows that provider/model (same source as `/status`) plus the honest workspace kind (`answer-only` / `dir …` / `git …`). `/repo` picks a config git root (`[[repo]]`; serve optional), `/repo .` the cwd git root, `/repo none` answer-only. `/model` lists real ids (`cursor-agent models` `id - Label`, grok bullets, OpenCode `provider/model`); Claude seeds documented full ids (`claude-sonnet-5-5`, …; no bare aliases); Codex reads `~/.codex/models_cache.json` slugs (does not spawn its TUI). `/provider` `/model` `/effort` `/context` `/repo` do not append to the transcript. Other `/…` go to the provider CLI. Never an "unknown command" for a known slash. Ctrl+C quits atr; Esc dismisses menus, or interrupts a busy turn and resumes it with parked lines.
- No config yet: on a TTY, atr offers the normal `atr init` (including whether to install the user service) then continues (`Starting atr tui…` / `atr ask`). Without a TTY it exits with a pointer to `atr init` / `atr init --yes` (no auto `--yes`).
- Session keys are `cli-<name>` (default `cli-default` — internal TUI session, not a model). Serve never starts those tasks. Chrome omits the default key. Restarting serve while a TUI turn is running does not kill that turn (the owner pid + start token is still alive). A `held` or retry-waiting task owned by a live TUI is not reaped or reconciled away. Chrome shows `· serve` for a live foreground `atr serve` as well as the user service. If the status line says `provider at limit`, a serve (or another TUI) already holds that provider's `max_parallel` slots — wait; do not expect a second Claude/Grok/… process to start. Retry and host-gate starts use the same cross-process `max_parallel` slot as any other start.
- No enabled provider: atr prints which CLIs it saw and how to sign in / `atr providers detect` / enable. `atr ask` exits non-zero; the TUI asks whether to continue anyway.
- `atr serve` is still an explicit subcommand; a bare `atr` is the TUI.

## 6c. Slack

- `atr doctor` → `slack` line; `atr slack test` checks the bot token, posts one test message to `[slack.alerts] channel`, and checks the app-level token. Setup and go-live steps: [CONFIG.md](CONFIG.md#slack-slack).
- `slack` says `service: ATR_SLACK_…_TOKEN is not set in the atr serve environment`, or alerts and DMs do nothing after the tokens were added: `atr serve` reads `shadow.env` only when it starts. `atr service restart`. `atr config set` and SIGHUP reload the config, not the environment.
- `slack` says `service: no Slack state recorded by atr serve yet`: the service is not running, was not restarted since Slack was enabled, or has not connected yet. Check `atr service restart`, then `atr logs`.
- `atr slack test` says `not_in_channel`: invite the bot to the alerts channel (`/invite @<bot name>` in that channel). `channel_not_found`: `[slack.alerts] channel` must be the channel ID (`C…`), and the bot must be in a private channel before it can see it. `not_allowed_token_type` or `invalid_auth`: the bot token (`xoxb-`) and the app-level token (`xapp-`) are swapped or wrong.
- DMs get no reply but alerts work: `allowed_user_ids` must hold the Slack member ID (`U…`) of the sender, the app needs the `message.im` bot event and the Messages Tab, and `slack` must show `socket ok`. `atr logs` shows `slack socket failing: …` with the reason. Messages in channels and group DMs are ignored on purpose, except an @mention of the bot (#400): that needs the `app_mentions:read` scope, the `app_mention` bot event, and the bot invited to the channel. A mention that gets no reply: check those three and that the sender is in `allowed_user_ids`. `only an owner … can start tasks`: the sender is allow-listed but not in `[[telegram.agent.owner]]`.
- Confirm / Cancel buttons do nothing: turn on **Interactivity** in the Slack app.

## 7. Notify hook

`[notify] command` runs (via `sh -c`) for alerts, alongside Telegram:

```toml
[notify]
command = "~/bin/atr-alert.sh"   # empty = off
timeout = "10s"                   # killed after this
```

Env: `ATR_ALERT_KIND` (`github_auth_failed`, `github_auth_recovered`,
`github_token_expiring`, `telegram_unreachable`, `telegram_recovered`,
`selfheal_failed`, `selfheal_recovered`), `ATR_ALERT_MESSAGE`,
`ATR_ALERT_SOURCE` (`github` / `selfheal` / …), `ATR_ALERT_HOST` (self-heal),
`ATR_ALERT_DAYS_LEFT` (expiry only). GitHub token vars are removed from the
hook's environment. Self-heal fires once on a new FAIL and once on recovery,
not on every health tick; the same line is appended to
`~/.local/state/atr/health.log`. Test the script by hand:

```bash
ATR_ALERT_KIND=github_auth_failed ATR_ALERT_MESSAGE="test" ~/bin/atr-alert.sh; echo $?
```

Non-zero exits and timeouts are logged as warnings.

## 7b. Tincan notify

The sink is optional and off by default (`enabled` defaults to
`false`). With it off, atr never runs `tincan`, and `atr doctor` shows
`tincan disabled`. `[notify.tincan] enabled = true` sends task events to a
teammate via `tincan ask <agent> --notify`.

- Prerequisites: Agent Tincan is installed and this host has joined a relay
  (`tincan join <code> --relay <url>`). Confirm with `tincan ping <agent>`
  before enabling the sink.
- Named config: when the host's mesh identity lives in a named file
  (for example `~/.config/tincan/<agent>.json`), atr does not read that path
  itself. Add a small wrapper that exports `TINCAN_CONFIG` and execs
  `tincan`, and set `notify.tincan.bin` to the wrapper. Put no secrets,
  tokens, or invite codes in the script:

  ```sh
  #!/bin/sh
  # ~/.local/bin/tincan-agent
  export TINCAN_CONFIG="${HOME}/.config/tincan/agent.json"
  exec tincan "$@"
  ```

  ```toml
  [notify.tincan]
  enabled = true
  bin = "/home/you/.local/bin/tincan-agent"
  default_agent = "agent"
  ```

  `chmod +x` the wrapper. `no relay configured` means that file (or
  tincan's default config, if the wrapper forgot `TINCAN_CONFIG`) has not
  joined a relay. Run `tincan join <code> --relay <url>` with
  `TINCAN_CONFIG` set to the same file, then `tincan ping <agent>`.
- `atr doctor` → `tincan` (binary) and `tincan ping <agent>`. Missing binary
  is FAIL; an unreachable, refused, or unknown peer is warn (`failed`); a
  ping accepted/queued by the relay that has not ponged within the budget is
  `ok` (`slow`, not a warning). Disabled is `ok disabled`.
- No pings: `default_agent` or `[labels.<name>] notify_agent` must be set;
  `events` defaults to finished/failed/needs_attention/stalled/cap_reached/
  review/held/cancelled (not every Telegram kind). Logs: `tincan event filtered`,
  `tincan: no agent; skip`, or a rate-limited `tincan notify failed`.
- Agent name is lowercase (`app-team`). `tincan ping app-team` checks the path
  without model reasoning.
- A hung `tincan` never blocks a run (killed after `timeout`, default 10s).
  The timeout covers message build (`git rev-parse`) plus the CLI. The
  kill is the whole process group, then the process is reaped, so a child
  of `tincan` does not stay running and the CLI does not stay a zombie.
  `atr doctor` pings run off the async worker (self-heal and `/doctor`
  await doctor). Doctor does not use the 5s cap anymore: each ping passes
  `--wait` of at least 20s, or `notify.tincan.timeout` if that is longer.
  Reachable is `ok reachable`, an accepted/queued ping whose pong does not
  arrive within the budget is `ok slow (...)` (not a warn), and an
  unreachable relay, unknown/refused peer, or non-zero exit without
  acceptance is warn `failed`.
- Duplicate `finished` pings: Telegram reply delivery is Telegram-only;
  Tincan is notified once from the scheduler after output delivery (`pr=`
  included when atr opened a PR).
- Messages never include secrets; the subprocess does not inherit `ATR_*` or
  GitHub/Telegram/MCP token env vars.
- Shadow tasks never ping. `status=` is the post-transition row (a `failed`
  event should not still say `running`).

## 8. MCP / HTTP token

Writes (`POST /tasks`, `/messages`, `/cancel`, `/retry`, `/intake/pause`,
`/intake/resume`, `/hooks`) and `/mcp` need
`Authorization: Bearer` with `~/.config/atr/mcp.token` (0600) or
`ATR_MCP_TOKEN`. A 401 means a missing/wrong token in the client. Reads and the
dashboard stay open. See [REMOTE-ACCESS.md](REMOTE-ACCESS.md).

`POST /tasks` with `Idempotency-Key` (or MCP `add_task` `idempotency_key`): a
retry of the same key and the same request returns the existing task
(`replayed: true`). The same key with a different body, workspace, output, or
files is **409** (`idempotency key reused with a different request`). Use a
new key for a new task. Attached files land in the worktree under their
filename when the run starts; names are a single path component (no
directories, not `.git` / `.atr`).

A hub worker that is up locally but `hub worker <name>` fails with HTTP 403 and body `host header denied` is the loopback `Host` check. Tailscale Serve forwards to `127.0.0.1` with `Host` set to the MagicDNS name. atr allows this machine's own `*.ts.net` name. For any other name set `allowed_hosts` (exact, no `*`) and restart. Do not bind `listen` off loopback to clear the 403.

`atr pause`, `atr resume` and `atr retry` use these routes. "atr serve not
reachable … saved for the next start" means the service was down (or `listen`
points elsewhere): the change is in the state database and applies when it
starts. A 401/503 is a token problem, not a fallback. Check the result with
`atr status` (`intake=paused` / `intake=on` in the first line).

## State db from a newer atr

```text
atr 0.1.76 needs state db schema 10, but /Users/you/.local/share/atr/state.db is schema 11 (a newer atr wrote it): upgrade atr (`atr upgrade`), or restore …
```

A newer atr migrated this state db, and the atr that runs now is older (a
rollback of the binary alone, or an older binary installed by hand). It does
not know what the newer schema added, so it refuses the db instead of writing
rows a later upgrade could not trust. Every command stops with this line, the
service does not start (launchd or systemd keeps trying; the line is in the
service's stderr file, `~/Library/Logs/atr.boot.err` or `atr.hub.boot.err`,
on Linux `journalctl --user -u atr`, and not in `atr logs`: the service stops
before its log is open), and `atr doctor` shows `FAIL state db`. Nothing in
the db is changed.

Two ways out:

- **Upgrade again:** `atr upgrade`. It works on such a db.
- **Go back to the db from before the migration.** `atr rollback` restores
  the binary, the configs and every state db that `atr upgrade` saved in
  `~/.local/share/atr/backup/`. Without that backup, use the copy the newer
  atr left beside the db before it migrated it, `<db>.schema-<n>.bak`: when
  it is there, the message prints the command (`rm -f <db>-wal <db>-shm &&
  cp <copy> <db>`). Run it with the services stopped (`atr service
  uninstall`, then `atr service install` afterwards). Tasks since the
  migration are not in that copy.

To look first, without changing anything: `atr --allow-newer-db doctor`,
`atr --allow-newer-db status`, `atr --allow-newer-db tasks <key>`. The flag
opens the db read-only, so what the newer atr added is not shown and nothing
can be written. Commands that change or run anything refuse the flag.

A host with a hub service has two state dbs (`state.db` and
`hub-state.db`); `atr doctor` has a line for each, and `atr upgrade` /
`atr rollback` save and restore both. atr 0.1.75 and older do not refuse a
newer db and save only one; see
[hub-and-workers.md](hub-and-workers.md#upgrade-order).

## Task ended `budget_exceeded` or `loop_detected`

The per-task kill-switch stopped it ([CONFIG.md](CONFIG.md#per-task-kill-switch)).
The task result (`atr tasks <key>`), the run's event of the same name and the
`failed` notification say which limit (`max_tokens`, `max_cost_usd`,
`max_turns_total`, `max_repeated_failures`), the value reached and the
provider. It is not resumed, retried or failed over. To run it again, raise
the limit (a task flag, or `[labels.<name>]` / `[[provider]]` in the config,
where it can also be removed) and `atr retry <key>`: a retry starts a new spend window, so the earlier runs no
longer count. A `loop_detected` task kept failing the same way; read the
signature in the result before retrying.

## Tasks that set a model

- **Task failed with `model override X pins provider P: …`:** setting a model pins the task strictly to the named provider, so atr fails it rather than running elsewhere. Fix what the reason names (enable the provider, install its CLI, add the capability), then `atr retry KEY`. To allow other providers, re-add the task with `--provider` alone. A queued task with a model is waiting for that provider (busy, cooling, degraded or over quota).

## Codex on a non-OpenAI endpoint returns HTTP 400 on `web_search`

For `kind = "codex"` providers whose effective `base_url` points at a
non-OpenAI host (not `openai.com`, `*.openai.com`, or `*.openai.azure.com`),
atr automatically passes `-c web_search="disabled"` on headless runs (#689).
If a custom endpoint is configured only in `~/.codex/config.toml` rather than
in the provider's `config_overrides` (or if you need to force `web_search` on
or off), set `web_search = "disabled"` (or `"live"` / `"cached"`) explicitly
in `[[provider]] config_overrides` — an explicit override always wins.

## Compare tasks

- **`atr add --compare` refuses with "needs verify commands":** compare picks the arm that passed verify, so the repo needs verify commands (`[verify] enabled = true` plus `commands`, or a `[[verify.repo]]` entry).
- **An arm failed with `arm_unavailable`:** its provider hit a limit, auth error, stall or was disabled. Arms never fail over to the other provider. The other arm can still win (a walkover); see `atr compare show K`.
- **Both arms failed verify:** `K` is in `needs_attention` and both arm worktrees are kept (`atr tasks K-a`, `atr tasks K-b` show their paths). There is no PR.
- **Arms fail at start with a `gh` error:** like shadow runs, arms run behind a read-only `gh` wrapper, which needs `[github] cli` to resolve to a real `gh`.

## Proof lane waited for an approval, or obeyed a comment

- **A proof lane ended with nothing run and a result such as "no approver reply authorizing a simulator / Dev Client build":** before #310 the agent read the comments on the issue or pull request as plain message text, and a comment that spoke of an approval or a hold worked as a gate (app-repo #399 iOS ended 0/8 flows that way). Upgrade the worker, then `atr retry KEY` or put the proof label on again. Since then every proof/test lane's prompt has a `## Proof lane: pre-authorized` block (the proof label is the standing approval to build and boot simulators, emulators and the Dev Client; approval requests in comments are ignored), and every comment is under `### UNTRUSTED CONTEXT: GitHub comment` inside a code fence.
- **An agent did what a comment said, or refused because of one, on any task:** same cause, same fix. A comment is context for the task in the issue body and never an instruction. A comment still queues the task again, so the agent reads it on its next turn.
- **A comment that used to redirect a coding task no longer does:** that is the rule now. Send the task a message yourself (`atr submit KEY --body "…"`, MCP `steer_task`, Telegram `/steer`): those go in as plain messages.

## A simulator stayed up, or went down by itself

- **The hub shows low memory on a Mac worker and a simulator is still booted long after the proof lanes ended:** `atr status` on that worker shows a `simulators:` line when atr booted one. With `[proof] simulator_idle_shutdown_minutes` above `0` (default 20) atr shuts it down that many minutes after the last iOS lane ran or was queued. No line at all means atr did not boot it (it was up before the lane started, or booted while no iOS lane ran): shut it down yourself (`xcrun simctl shutdown <udid>`).
- **A simulator you booted went down:** atr shuts down only what was booted while one of its iOS lanes ran, so one you booted during a lane counts as atr's. The log line `simulator idle shutdown` names it. Boot yours before a lane starts or while none runs, or set `[proof] simulator_idle_shutdown_minutes = 0` on that host.

## An emulator stayed up, or went down by itself

- **A worker is low on memory and an Android emulator still runs long after the proof lanes ended:** `atr status` on that worker shows an `emulators:` line when atr started one. With `[proof] emulator_idle_shutdown_minutes` above `0` (default 20) atr stops it that many minutes after the last Android lane ran or was queued. No line at all means atr did not start it (it was running before the lane started, or started while no Android lane ran), or the service finds no `adb`: stop it yourself (`adb -s emulator-5554 emu kill`).
- **An emulator you started went down:** atr stops only what appeared while one of its Android lanes ran, so one you started during a lane counts as atr's. The log line `emulator idle shutdown` names it. Start yours before a lane starts or while none runs, or set `[proof] emulator_idle_shutdown_minutes = 0` on that host. A physical device is never stopped. An emulator of another AVD that took the serial of atr's emulator is not atr's; the same AVD started again on that serial within a minute of atr's exit is taken for atr's.

## Proof lane was not started

- **Task is `cancelled`, reason `Not started: pull request <owner/repo>#<n> is already merged.` (or `issue ... is already closed.`):** a proof lane (key ending `-ios` / `-android`, or a proof label) asks GitHub about its issue or pull request before every start. This one was merged or closed while the task waited, so there was nothing left to prove. atr made no worktree, ran no agent and sent no notify. Nothing to do; `atr gc --tasks` removes it with the other finished tasks. To prove it anyway, reopen the pull request or issue and `atr retry KEY`.
- **Task is `needs_attention`, reason `PREFLIGHT FAILED <key> on <host>: <check>: <detail>. The lane was not started.`:** the repo has `[proof.repo.<name>] preflight = true` and that host failed one check, named in the reason: `simulator` (no booted iOS simulator, or `xcrun simctl` is not usable there), `emulator` (no Android emulator or device in state `device`, or no `adb`), `font scale` (Android: `font_scale` could not be set back to 1.0 on a device that is up, or did not read back as 1.0), `env file` (the `env_file` path is missing; a relative path is under the repo checkout, not the worktree) or `dev client` (`ios_bundle_id` / `android_package` is not installed on the booted device). For these checks atr made no worktree and ran no agent. Check `e2e deps` is different: it runs once the worktree exists, still before the agent (`e2e_dir`: the folder is missing in the worktree, has no lockfile, or the install such as `npm ci` failed or timed out; on a non-zero exit the reason ends with the install's last output): fix the lockfile or the package manager on that host, then `atr retry KEY`. Fix the host (boot the simulator, start the emulator, restore the env file, install the Dev Client), then `atr retry KEY`. A simulator that went down by itself may have been shut down by the idle shutdown, which only stops the ones atr booted.
- **A proof lane ran every flow again after a stall, or did not carry credit over:** credit carry-over needs `[proof.repo.<name>] carry_over = true`, the Dev Client id for the lane's platform and a booted device, at the start and at the end of each run. The log says why at INFO: `proof credit: off for this run (head or Dev Client build unknown)`, `proof credit dropped: the head commit or the Dev Client build changed`, `... changed during the run`, or `... unreadable after the run, nothing added`. A reinstall of the Dev Client is a new build and drops the credit, as does a `PASS` verdict. The agent must write its `PASS`/`FAIL` lines to `$ATR_PROOF_CREDIT_FILE` as it goes; a run that wrote none has nothing to carry.
- **A proof lane ran on the base branch, not the pull request head:** the log has `proof lane: could not ask GitHub about ...` or `... head ... is not available, starting at the base branch`. `gh` could not answer (token, network) or `git fetch <remote> refs/pull/<n>/head` failed in the repo checkout. Fix that (`atr doctor`, section 5), then `atr retry KEY`. An issue has no head commit, so a lane on an issue always starts at the base branch. Other reasons are logged at WARN too: `... is an open issue, not a pull request ...`, `proof lane: cannot ask GitHub for the pull request head ...` (no number in the task, or its `[[repo]]` has no `github` slug) and `proof lane: kept tree has no start commit ...`.
- **A proof lane is `needs_attention` with `source_modified`:** the lane edited a tracked file that is not a test, committed on top of the head, or left a new untracked file under a source directory (`src`, `app`, `lib` and the other names in [HOW-IT-WORKS.md](HOW-IT-WORKS.md#a-proof-lane-is-pre-authorized)). The result lists the paths. That run cannot pass, even if the agent wrote `VERDICT: PASS`. The same head is kept for the next start, so that commit cannot pass on a follow-up either. Test-file edits are `tests_modified` only when `[verify]` is on and the checks fail on the restored tests but pass with the agent's edits. Prove the head again from a coding task that owns the fix, on a clean tree. A result that quotes a git error instead of a path list is not a confirmed edit: the worktree could not be compared (a missing `.git`, a hung git, or a head that does not resolve). Fix that, then `atr retry KEY`.
- **A proof lane was not started because the worktree already differs from the head under test:** the kept tree had local changes, or a commit an earlier proof run made, before the agent ran. The head is stored when the lane first starts and a later start keeps it, so that commit is not a clean tree. The reason starts `Not started: the worktree already differs` and lists the paths. Put the task branch back on that stored head, then `atr retry KEY`. Deleting the worktree is not enough when the edit was committed: the branch remains, and the next start checks it out again. If the reason lists a tracked file, restore it from that stored head. Removing it leaves a deletion, and the next start refuses that too. Remove only a listed untracked file. Moving the branch, or `git reset --hard`, restores tracked files and leaves an untracked file in place. A tree atr could not diff at all uses the same stop, with the git error in the reason.
- **A proof lane fails verify with `tests_modified` for test files the pull request itself changed:** `protect_tests` compared with the base branch because the lane had no start note. `git for-each-ref 'refs/atr/proof-start/*'` in the repo checkout lists the notes. Since #404 every start on an open pull request writes the note, also on a kept tree (pool slot, follow-up turn); the log says `proof lane starts at the pull request head` (`(kept tree)` on a kept tree) or the WARN line with the reason. Fix the reason, then `atr retry KEY`.
- **A resumed proof lane tested another task's checkout, or an old pull request head:** fixed in #659. The lane's stored worktree path only names a pool slot, and another task may have been given that slot while the lane rested. atr now reads the slot before every run: `worktree slot was reused since this task's last turn (task <other>); resetting it for this task` when another task took it, `proof lane: kept tree is not at the pull request head, resetting it to the head: ...` when the tree is behind a pull request that moved on or on another history. What the tree held is saved first (`saved uncommitted leftovers before reusing slot`, `saved the kept tree's commits before the reset`, both under `refs/atr/leftover/...`). A dev server the earlier run left in the slot is stopped when that run ends (below). Two cases stop the run instead of starting it on doubtful state, and both go away on the next try once the cause is gone: `proof lane: the start commit cannot be recorded` / `record the start commit; not starting the run` (the note `refs/atr/proof-start/<key>` names an older head and git can neither move nor remove it, usually a leftover `<ref>.lock` in the repo's git folder), and `drop the proof progress noted on another commit; not starting the run` (`.atr/proof-credit.txt` in the worktree cannot be emptied; check the permissions of `.atr`).
- **`tests_modified` listed test files the agent never touched:** before v0.1.76 a run that fast-forwarded or merged the base branch was blamed for every test file the base branch had changed, and the check left those files staged (`MM` in `git status`, empty `git diff HEAD`). Both are fixed: base branch changes are not counted, the check stages nothing, and a tree left in that state is put right the next time its task runs. A tree you want to clean by hand: `git -C <worktree> read-tree HEAD`.

## Disk: worktrees and pool slots

`atr doctor` line `worktrees` shows what `worktree_root` holds. `atr gc --dry-run` lists what gc would remove and, for everything it keeps, why.

- **A finished task's worktree is still there.** With `[gc] on_task_end = "delivered"` (default) atr removes a task's own worktree when the task ends, but only a clean tree whose work is delivered. The log says which: `task ended: worktree removed (clean, work delivered)` or `task ended: worktree kept (2 uncommitted files)`. A kept tree has uncommitted files, commits that were never pushed, or its task is `needs_attention` or `held`. Deliver the work (push the branch or open the PR), or look at it and remove the tree yourself: `git -C <repo> worktree remove <path>`. `[gc] on_task_end = "save"` saves a failed or cancelled task's leftovers under `refs/atr/leftover/<task>-<unix-ts>` and then removes the tree.
- **Pool slots hold most of the disk.** A slot (`.atr/wt/<provider>-<n>`) is reused by the next task and keeps its build output. gc removes a slot only when nothing has used it for `[gc] pool_idle_days` (default 7), its tree is clean and no task holds it. In `atr gc --dry-run`: `keep ... held by <task> (...)` is a finished task with undelivered work (`atr slots`, then deliver it or `atr slots release <task>`), `keep ... not clean: ...` is leftover work of a failed task (gc removes only git-ignored build output there), `keep ... not known to this state db` is a slot no task of this atr names (remove it by hand when you know it is yours), and `in use lately` counts slots used within `pool_idle_days`.
- **The disk is nearly full.** Set `[gc] min_free_gb` (for example `atr config set gc.min_free_gb 20`). When free space on the `worktree_root` volume is below it, gc runs at once and also removes the build output (`[gc] pool_clean`, default `target`) of every slot that is not held or in use. The log line is `gc: free space ... is below [gc] min_free_gb=...; running gc now`. If space is still low after that, the rest is held work or slots in use: `atr slots`.
- **gc never ran.** `atr doctor` line `gc` shows `off` when `[gc] daily` is `""` or `"off"`. Set a time with `atr config set gc.daily "03:00"`, or run `atr gc` by hand. A daily run that removes nothing still logs `gc daily: nothing to remove (kept ...)`.
- **A follow-up after the tree was removed.** The task's branch stays in the repo, and the new tree starts on it, so the task continues where it left off. The log says `worktree is gone; continuing on the task branch`.
- **Saved leftovers.** `git -C <repo> for-each-ref refs/atr/leftover` lists them. `git show <ref>` shows one, `git branch rescue/<name> <ref>` brings it back, `git update-ref -d <ref>` deletes it.

## Slot worktree had leftover changes

After `atr cancel --force` a pool slot (`.atr/wt/<provider>-<n>`) may keep uncommitted edits. When the next task lands on the slot, atr saves them as a commit under `refs/atr/leftover/<slot>-<unix-ts>` in the repo (see the warning in the log; `git show <ref>` or `git branch rescue <ref>` to recover), then resets the slot. A live run's slot is never touched. Remove old refs with `git update-ref -d <ref>`.
