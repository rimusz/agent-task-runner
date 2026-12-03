# Changelog

## Unreleased

### Added

- Hub-owned shared config (`[shared_config]`, default off; #210). The hub (`serve = true`) publishes one versioned copy of its provider class lists (`[labels.<name>] providers`, `strict`, `priority`) and its hub-routed repo list (`name`, `github`, `notify_agent`), plus each `[[worker]]` label, at read-only `GET /shared-config`. A worker (`hub_url`, optional `worker`) pulls it on start and every `poll_interval` (default `60s`), keeps the last copy beside its state db, and lays it over its own config at every load, so a restart with the hub down still uses the hub's lists. Slots, platforms, paths, `[[provider]]` blocks and tokens are never shared and the worker's config file is never rewritten. The version is a hash of the lists; a worker reports the one it applied in `/status` (`shared_config`), and the hub flags a worker that differs in `atr worker list` (`config DRIFT: has <v> (hub <v>)`, `config NOT FOLLOWING`), `atr status`, a dashboard banner and `atr doctor`. A shared provider or repo a worker does not have is reported, not invented (`no [[provider]] here for: …`, `no [[repo]] checkout here for: …`); a repo that `[hub.allowed_workers]` keeps on other workers is not reported on a worker outside its list. New commands: `atr config shared [--json]`, `atr config pull`, `atr config class set|remove`; Telegram and Slack `/config shared`, `/config pull`, `/config class set|remove …`, `/config repo add|remove|notify …` (owner chats, Confirm first; a following worker refuses edits with `edit the lists on the hub`). Not in this change: workers do not clone a repo the hub adds, and a new version reaches a worker by its poll, not a push. Guide: `docs/hub-and-workers.md#shared-config`.

- Swarm awareness (`[swarm_awareness]`, default off). On one host and one repo, a running task gets a queued note when another running task changes a file it already read (one note per file and task, rate-limited, next turn only). `atr message` and MCP `message_task` send to one running peer or all of them on that repo; both tasks log it; a key that is not running or not on the repo is refused. Providers without file-read stream events (codex, cursor, and a non-JSON output format) are reported `unsupported` and do nothing. Label `atr:no-swarm` opts a task out. `atr doctor` prints one line. One-writer-per-branch is unchanged. See CONFIG.md.

- agy model fallback. A Gemini quota limit cools that model only and retries the same task on `[[provider]] fallback_models` (default `claude-sonnet-5-5-medium`, then `claude-opus-5-5-medium`; a signed-in `agy models` listing has no OpenAI id, so OpenAI is not in the chain). The provider cools and fails over only when every model in the chain is cooling. `atr status`, `atr providers`, and the dashboard show the active model.
- `atr doctor` prints `host slots` with this host's `[host]` task caps (`testing 1, coding 3, research 3, total 3, heavy off`), or `no caps set (14 cores, 48 GiB)` when every cap is 0 (#214). That is a warning on a hub that also runs tasks itself (a `local = true` worker) and informational elsewhere. On a hub, doctor adds one `hub slots <worker>` line per reachable remote worker from its `/status`, a warning when the worker reports no caps or no `host.slots`. `atr worker list` prints `slots: no caps set` for such a worker instead of nothing. `config/example.toml` lists the five cap keys.
- Telegram agent (`[telegram.agent]`, default off). A named persona in the assistant's stable prompt, host-local memory (`MEMORY.md` and `log/YYYY-MM-DD.md`, mode 0700/0600, a git repo with no remote), and a live hub/swarm status block after the variable marker. Plain-language work is one `ATR: /add … --labels <one class>` (or `ATR: /label` when `allow_issue_labels` is on) and still waits for Confirm. `/remember` needs no Confirm; `/forget` and `/label` do. Secrets are refused, not stored. `atr status` / `atr doctor` add one line only while the agent is on; dashboard JSON gains `telegram_agent` counts and never the memory text. With the table absent, status, doctor, dashboard JSON, and the assistant prefix (aside from this skill text) stay as they were. See CONFIG.md.
- Nixer proof scope (E-ATR-PROOF-SCOPE). A task whose repo basename is `nixer-app` and whose labels include `proof` and/or `atr:test` (or `[hub] proof_class_label` when set), and not `atr:code` (or `[hub] coding_class_label`), stores `loop_flows`. The worker runs one full pass of the Dev Client suite, then 5 loops of only those flows. 5/5 is PASS. 1–4/5 is FLAKY (not PASS). 0/5 is FAIL. Set them with `atr add --loop-flows customer.smoke,provider.smoke` (also `POST /tasks` and MCP `add_task` field `loop_flows`), or a brief line `loop-flows: customer.smoke,provider.smoke` (the flag wins). When both are absent, atr derives the set from the pull request's changed files using `config/proof-scope.toml` (a repo may override with `.atr/proof-scope.toml` or `qa/e2e/proof-scope.toml`). Unknown paths add no flows. An empty derivation loops the whole suite and records `loop-flows fallback: all suite flows (...)`. A non-proof task that passes the flag stores the list and records `loop-flows ignored: not a Nixer proof lane`. The worker sees `ATR_LOOP_FLOWS` and a `## Proof scope (E-ATR-PROOF-SCOPE)` block. `atr status --json` and the dashboard show `loop_flows` and `loop_flows_note`.

- Per-label provider lists. `[labels.<name>]` takes optional `providers` (ordered; empty keeps the global `[[provider]]` order), `strict` (default false; a strict list never falls back outside it), and `priority` (default 0; lower starts first, ahead of cache window, batch, and age). A task's class is only its labels. Pick order stays: strict model pin, Telegram assistant list, driver / task provider / soft hint (a hint outside a strict list is skipped), the class list (`needs:` still applies), the TUI list, then the global order. `atr status` (text and `--json`), `atr providers`, the dashboard, and `atr doctor` show lines such as `class atr:test: claude > grok > agy > spark` and `class atr:code (strict): claude > agy > grok > spark`. Doctor warns when a listed provider is disabled. A waiting task blocked by a strict list carries that line in `why`. `atr config set labels.<name>.providers|strict|priority` (and Telegram `/config set`) edits them. `[hub] proof_class_label` and `coding_class_label` (empty = off) are added in the hub's one claim edit. A class label may also be an intake label: the claim keeps it (intake `atr:go` still drops `atr:go` and adds `atr:test`; intake `atr:test` or `atr:code` stays), and the end of the cycle removes that kept label in one edit so the next poll does not claim again. A later re-label starts a new cycle. An issue with more than one class label (a `[labels.<name>]` provider list, an intake label, or either class-label key) is not claimed; the hub posts one comment per issue and label set (`atr hub: more than one class label (atr:code, atr:test); keep exactly one`) and does not wake or edit labels. A task with two class lists never starts: `needs_attention` with `more than one class label: a, b (one allowed)`, visible in `atr status` and the dashboard. `atr add --labels`, `POST /tasks` and MCP `add_task` reject that set up front. A `provider:` pin outside a strict class list is still skipped unless a model pin names that provider. See CONFIG.md and HUB.md.
- Hub mode (opt-in; off unless `[hub] enabled = true`): one atr assigns GitHub issues labelled `atr:go` to a `[[worker]]` list with no LLM. Proof issues split into iOS and Android lanes (`atr:<worker>:ios|android`) across free workers, one free worker takes both, coding issues go whole to one free worker. The hub reads each worker's tokenless `/status`, claims with one `gh issue edit` (assignments in new SQLite tables), retries a failed local lane once or moves a failed remote lane to another healthy worker, and sends exactly one Tincan wake per issue (all passed, or a final fail; recorded so a restart never repeats it). New `atr worker list|add|remove` (`add` checks `/status`, GitHub auth and capabilities before writing the entry; `--disabled` writes it off), `atr config get|set worker.<name>.<key>`, `atr doctor` hub checks. Pushed worker events are a documented follow-up (atr has no Tincan receive path). See `docs/HUB.md`.
- A lane label (`atr:<name>:ios` / `:android`) on a watched repo gives a lane-scoped task on any atr: key `<repo>-<issue>-ios|android` and a one-line prompt telling the agent to run only that lane. Plain labels keep today's key. Comments starting `atr-hub:` are not ingested as follow-ups.
- `/status` gains read-only `runner_lock` (`{configured, held, stale, since, owner}` from the new optional `[host] runner_lock_path`, a mkdir lock dir whose pid must be alive) and `capabilities` (`{ios, android}`: `xcrun simctl help` and `adb`, cached).
- Daily auth probe inside `atr serve` (not over SSH) for each enabled provider: Claude login and expiry, Grok refreshability and `expires_at` only, Cursor login-keychain status, Codex auth (an API key has no expiry), and Spark. Spark is a TCP check of the host and port in `model_providers.spark.base_url` (a `/v1` path is ignored). When that override is unset, the check stays `127.0.0.1:8091`. A Telegram warning goes out through the existing alert path when a CLI is logged out or expires within 24 hours. Token values are not logged. `atr doctor` shows the same check when it is not a unit test.
- Cursor plan usage refreshes an expired access token, or a usage call that returns HTTP 401, with the login-keychain item `cursor-refresh-token` (account `cursor-user`). The POST is `https://api2.cursor.sh/oauth/token` with `grant_type=refresh_token` and `client_id=cli`, matching `cursor-agent`. A `session_rt_` refresh token sends a DPoP proof from `cursor-dpop-key`. The new access token is written back to `cursor-access-token` via `security -i`, or kept in the serve process if that write fails. Tokens are not logged.

### Fixed

- `atr doctor` `tincan ping <agent>` now passes `--wait` and captures stderr so
  a live peer whose relay request was accepted/queued (timed out waiting for
  the pong) reports `ok` (`slow (...)`) instead of `warn`; refused, unknown,
  or unreachable peers still report `warn` (`failed: ...`) (#217).

- Runner-lock sweep killed a live CLI (#181). A host script that took `[host] runner_lock_path` with an owner that is not a task key (`atr-proof`) and wrote the live CLI pid as `task_pid` was swept as `terminal-owner`, and the CLI's process group got SIGTERM. The sweep now treats a lock as held when any listed pid is a live atr run's CLI or a descendant, whatever the owner, and also drops live-run pids from every sweep kill set. A spared lock logs `runner lock not reaped: a listed pid belongs to a live run` and alerts once (Telegram and `[notify] command`, kind `runner_lock_live_block`). Every reap logs `runner lock reap` with owner, reason, and pids. The CLI now gets `ATR_TASK_KEY` so host lock scripts can write the real task key as owner.

- Schema v4 migration. DBs already at `user_version` 3 never got `tasks.liveness_paths` (and other late `tasks` columns), because their `ALTER`s only ran inside the v1 step, so `atr serve` exited with `no such column: liveness_paths` after upgrading to 0.1.72. A new idempotent v4 step adds any of those columns that `PRAGMA table_info` does not list.
- E-ATR-LOCK-LEAK. A task that finishes, fails, times out, is cancelled, or is stall-killed, and an `atr serve` shutdown, now stops the dev server attributed to that task and releases `[host] runner_lock_path` when that task owns the directory. Attribution is the lock's `pid`, `task_pid`, and `metro_pids` (and their children, plus a listener on `metro_port`) while this task owns the lock or the lock is already stale, and the CLI's descendants seen during the run, including a `setsid` process later reparented to pid 1. Pids recorded while the run was alive are still stopped when the lock directory is already gone. A configured lock is free when the directory is absent, its pid is dead, or its `owner` task is terminal or missing. `/status` reports `held=false` and `stale=true` for those cases, and the status, self-heal, and gc passes stop the leftover pids and remove the directory. An empty `runner_lock_path` stays unconfigured. atr still does not create the lock, and there is no `atr unlock` command. Main already reaps CLI descendants that were still in the process tree (`reap_leftovers` plus a start token) and already stops `atr serve` on SIGTERM; this change keeps the external lock and the persisted pid record.

- Hub end-wakes for proof lanes the hub did not claim. Dispatcher keys `{worker}-{issue}-{sha}-ios|android` and `-rN` match even when `issue` is null and the repo is the `[[repo]]` name, `owner/name`, or a checkout path ending in the name or `{name}-atr`. A 7+ character sha is not the issue number. The newest `/status` task for a lane is the current head. The hub records that lane when it is `needs_attention`, `running`, `queued`, or `held`, or when `updated` is within 24 hours, and records the sibling lane of the same issue in the same pass. It does not retry, move, or edit GitHub for that adopt. A pass wake still waits until both iOS and Android have passed. A final fail, including `needs_attention` on an already-retried `-rN` key, wakes immediately even if the other lane is still running. One wake is stored so a restart does not repeat it. A claim edit that fails restores the lanes and wake it replaced. `/status` tasks include `updated`.

- Auth probe false alarms: a wiped `~/.claude/.credentials.json` (empty tokens, `expiresAt` 0) next to a live `CLAUDE_CODE_OAUTH_TOKEN` is reported as logged in via the env token, not "expired at 1970" (this was the selfheal `auth claude` FAIL on a host running Claude through the env token); `expiresAt` 0 is never read as an expiry. Grok tokens nested one level under an account-id key in `~/.grok/auth.json` are found (token values are still never printed). On macOS `atr doctor` checks the agy `gemini`/`antigravity` keychain item with `security find-generic-password` without `-w`/`-g` (presence only, the secret is not read) and reports it present instead of "not verified".
- `atr status` usage cells use the same one-line plan format as the dashboard. Labels stay short, one reset date is shown, and billing / extra-credit dollars are left out. Examples: `weekly 12% · resets Nov 27`, `5h 1% · 7d 4% · resets Nov 28`. Codex API-key logins show `API key; usage not supported`. Spark stays `-`. An empty meter stays `usage: not reported`.

- The dashboard usage column is one line per provider. Stored windows and the vendor plan meter are merged, labels are short (`5h`, `7d`, `models`, `other`, `on-demand`), and a single reset date is the later one when the windows differ. Examples: `5h 1% · 7d 4% · resets Nov 28`, `weekly 12% · resets Nov 27`, `models 67.3% · other 100% · on-demand 101.1% · resets Dec 16`. Codex API-key logins show `API key; usage not supported`. Spark stays `-`. No billing or extra-credit text.
- Dashboard provider rows no longer show an extra-credits column or billing text (`no billing reply`, `_x.ai/billing`). Spark (including a Codex-kind Spark provider) shows `-` and no `plan_line`. A Codex API-key login shows `codex auth is an API key; usage not supported`. Claude `plan_line` dates use the short form (`Nov 28`). A passed stored five-hour window (`not a current meter`) is left off that line; current meters stay, for example `seven_day 4.0% resets Nov 28`. `atr usage --plan` still reports the stale window as `unknown`.

- `atr usage --plan` Cursor no longer reports `unknown` / "Cursor session has no user id" when `cursorAuth/userId` is missing and `cursorAuth/accessToken` in `state.vscdb` is not a JWT. The WorkOS user id is read from `stripeMembershipAuthId`, `cachedScopedProfile.authId`, `glass.lastSignedInAuthId`, or `~/.cursor/cli-config.json` `authInfo.authId`. On macOS an encrypted desktop token is read from the keychain item `cursor-access-token` (account `cursor-user`). If that item cannot be read, the row stays `unknown` and names that item.
- A stored Claude `claude_stream` window whose `resets_at` is already past is not shown as the current meter. It is `unknown` with source `stored claude_stream (stale)`. A window that has not reset, or has no `resets_at`, is unchanged. The old utilization is not rolled forward.

- `--output branch` commits uncommitted worktree edits before
  `git push` (same message and author rules as `--output pr`). A clean
  tree does not get an empty commit. When HEAD already matches its
  upstream, the push is skipped. The branch prompt tells the agent that
  atr commits and pushes, and not to run `git commit` or `git push`.

- `atr doctor` no longer caps `tincan ping` at 5s. The ping waits at least
  20s, or `notify.tincan.timeout` when that is longer (real pongs take
  about 10–12s, so the 5s cap warned on a healthy relay). A ping that
  exceeds the budget is warn `slow`; a non-zero exit or a missing spawn
  is warn `failed`.

- Hitting `[[provider]] run_timeout` (the per-run wall-clock cap, default
  `90m`) is no longer reported as a stall / CLI hang / heartbeat, and no
  longer cools the provider as a usage `limit`. Telegram now sends
  `cap reached <task> provider=<p> after <dur>, resuming same session (n/max)`
  or, when same-session resumes are exhausted,
  `cap reached <task>, same-session retries exhausted (n/max), <next action>`.
  Real heartbeat hangs still use `stalled … (CLI hang / heartbeat)`.
- Cap exhaustion on a task that pinned a provider (`--provider`,
  `provider:` label, `--model`, or a compare-arm strict pin) no longer
  overflows to the next provider. The task is `needs_attention` unless
  `overflow_on_cap` is true. Unpinned tasks still overflow. Real
  usage-limit overflow is unchanged.
- Hub: keep a repo on named workers (#216). The hub no longer hands a lane to a worker that would never start it: one whose `/status` shows GitHub intake off, no `[[repo]]` for that GitHub repo, or a label list without its hand-over label (`atr:<name>`, `:ios`, `:android`). Such a lane used to be assigned, never acknowledged, and moved or released after `ack_timeout`; now the issue waits with the reason per worker (`hub waiting: … rsmbp: GitHub intake off`). The hub finds a lane's task under the worker's own `[[repo]] name` for that GitHub repo, so hub and worker may name it differently. `[hub.allowed_workers]` also takes a `[[repo]]` name as key; a key or worker name that cannot work is reported by `atr doctor` (`hub allowed_workers`) and `atr worker list` (`allowed: …`) instead of silently leaving the repo open; a worker label added by hand for a worker outside the list is removed (`worker_not_allowed`). With `[hub] enabled`, a host's own poller ignores hub intake labels on a hub-routed repo, so a leftover `label = "atr:code"` no longer starts the task on the hub host. See HUB.md "Which worker can take a repo".

### Added

- Read-only vendor plan meters: MCP `plan_usage`, `atr usage --plan` (`--json`), and a dashboard `plan_line`. One adapter per supported provider (claude, grok, cursor, codex, gemini, opencode). Local spark and Ollama, and any provider without a proven meter, return `status: unknown` and a reason. HTTP is GET-only against a tested allow-list. Session tokens are not logged, returned, or stored. One failure does not drop the other providers. Cached in memory for about five minutes. `ATR_PLAN_USAGE=off` skips the reads.
- `[notify.tincan]` pushes task-lifecycle events to an Agent Tincan teammate
  (`tincan ask <agent> --notify --json`). Same `Event` names as Telegram;
  empty `events` is a default subset (finished, failed, needs_attention,
  stalled, cap_reached, review, held, cancelled). Owner is `default_agent`
  or `[labels.<name>] notify_agent`. Fire-and-forget (10s timeout covering
  message build + CLI); `atr doctor` checks the binary and `tincan ping
  <agent>` when enabled. One event is one ping; `status=` is the
  post-transition row; `finished` waits until output delivery so `pr=` is set.
  A timeout kills the process group and reaps it. `default_agent` /
  `notify_agent` must be a single name. `atr doctor` pings run off the
  async worker.

  ```toml
  [notify.tincan]
  enabled = true
  default_agent = "nixer"

  [labels.proof]
  notify_agent = "nixer"
  ```

- Per-task and per-label overrides for the run cap and same-session resume
  budget. Precedence: task (`atr add --run-timeout` / `--stall-resumes` /
  `--overflow-on-cap` / `--labels`, HTTP/MCP fields) > `[labels.<name>]` >
  `[[provider]] run_timeout` / `stall_resumes`. Global defaults are
  unchanged.

  ```toml
  [labels.proof]
  run_timeout = "3h"
  stall_resumes = 4
  ```
