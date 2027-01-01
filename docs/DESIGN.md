# atr design

Day-to-day use: [README](../README.md). Providers, caching, MCP, CI:
[HOW-IT-WORKS.md](HOW-IT-WORKS.md). Config keys: [CONFIG.md](CONFIG.md).
GitHub auth: [GITHUB.md](GITHUB.md).

atr is a local daemon that drives official coding-agent CLIs on existing
subscription plans. It does not call vendor HTTP APIs itself and it does not
bill per run. Providers today: Claude Code, Grok Build, Cursor CLI, Codex,
Antigravity CLI, and OpenCode (including named presets). Configuration is TOML.
Nothing is hardcoded except built-in OpenCode presets.

## Operator UX

`atr init` is the whole setup: write config / prompt / launcher, detect CLIs,
install the two user services (worker `dev.atr.serve` and hub `dev.atr.hub`
on macOS, `atr.service` and `atr-hub.service` on Linux; see
[11. Service](#11-service)), run doctor. Example config is neutral. Unknown TOML keys are ignored (doctor warns
with the nearest valid name) so rollbacks work. `[[provider]]` can be name+kind; kind fills CLI flags.
`atr providers` edits TOML with comments kept and SIGHUPs serve. `atr doctor`
prints one ok/warn/FAIL line per check. `atr upgrade` / `rollback` / `service`
/ `logs` cover ops (`upgrade`/`rollback` also refresh the atr skill). Existing configs keep their values; init never auto-rewrites
them.

**Auth:** Claude / Codex / Cursor / Grok keep their own CLI logins. OpenCode
presets (Kimi, Qwen, GLM, DeepSeek, MiniMax, MiMo, Ollama, spark) store the
API key in `shadow.env` only and write base URL + `{env:VAR}` into
`opencode.json`. `[[preset]]` is name → kind + model (no keys).

## Paths and names

- Binary: `atr`. LaunchAgent labels: `dev.atr.serve` (worker) and `dev.atr.hub` (hub); systemd units `atr.service` and `atr-hub.service`.
- Config default: `~/.config/atr/config.toml` on every OS. Override with
  `--config` or `ATR_CONFIG`.
- State DB defaults to `~/.local/share/atr/state.db` (an existing
  `~/.config/atr/state.db` is reused if the default is missing).
- Worktrees under a configured root, on branch `{worktree_branch_prefix}/{key}` (or the existing branch named by `atr add --branch`)
  (default prefix `atr`).
- GitHub watch label defaults to `for:atr`. Task keys are configurable
  (`task_key_prefix`); examples in docs use `demo-1`.

## 1. Intake

A task is a prompt plus an optional workspace (`git` / `dir` / `none`). Issue
numbers are optional. GitHub-label intake is one source; it still keys tasks
as `{prefix}-{issue}` and still posts via the agent prompt (`gh issue comment`
/ `gh pr create`). atr does not add its own GitHub comments on `output = reply`.

- **GitHub:** poll a configured repo for issues labelled `for:atr` (`gh` API,
  interval from TOML). One task = one issue. Later comments queue as the next
  turn if a run is already live. A comment reaches the agent as fenced,
  labelled untrusted context, never as an instruction or an approval gate
  ([HOW-IT-WORKS.md](HOW-IT-WORKS.md#github-comments-are-untrusted-context)).
  Workspace `git`, output `reply`.
- **HTTP:** `POST /tasks` creates a generic task; `POST /tasks/{key}/messages`
  is a follow-up. Exit-code contract: 0 accepted, 75 = task busy → message
  **queued** (not resent, not superseding), 1 = error. `GET /tasks/{key}` and
  `GET /tasks/{key}/result` read status and the stored result.
  Optional header `Idempotency-Key` (JSON field fallback) persists the create
  so a retry after a successful enqueue returns the same task; the same key
  with a different request is 409. Optional `files` are stored under the state
  directory and copied into the worktree by filename once the tree exists.
- **CLI:** `atr add` (prompt + `--dir` / `--repo` / neither) and `atr submit`.
- **TUI / ask:** a bare `atr` (or `atr tui`) is an interactive in-process
  chat TUI (ratatui transcript + composer + under-input status strip). `atr ask "prompt"` is
  the one-shot / CI entrypoint on the same engine (no alternate screen).
  The TUI is the provider CLI; atr proxies the turn and keeps the prompt
  cache / session. A session is a normal task keyed `cli-<name>` (default
  `cli-default` — the in-process TUI session, not a model; chrome omits it),
  separate from Telegram `tg<chat>`. Serve is not required and never
  auto-dispatches `cli-*` keys — serve owns daemon work; the TUI / `ask`
  process owns those sessions. Coexistence: `owners` (pid, start token,
  kind `serve`/`tui`) plus `runs.owner_*` / `tasks.owner_*`. The start
  token is whitespace-free (Linux `/proc` starttime, macOS `ps` lstart as
  epoch seconds) so the pidfile `{pid} {started}` keeps the whole token.
  Serve must
  not reap or reconcile a run whose owner is still alive. `max_parallel`
  is enforced in `try_start_run` (`BEGIN IMMEDIATE`) across live owners;
  TUI turns share the cap. Provider: session pin → `--provider` →
  optional `[tui] providers` → global `[[provider]]` order.   `/provider`
  and `/model` are atr-local (list/pick). `/repo` is the mid-session git
  workspace picker (config `[[repo]]` roots; `/repo .`; `/repo none`).
  `/model` sets a per-session,
  per-provider `--model` override from that provider's session / config /
  detect / last-run / a cached CLI `models` catalog
  (Grok / OpenCode / Cursor `id - Label`; Claude documented full ids
  only, no bare aliases; Codex reads
  `~/.codex/models_cache.json` slugs — never spawn its TUI). Host
  `/provider` `/model` `/effort` `/context` `/repo` do not append to the transcript.
  `/effort` / `/context` are per-provider session knobs applied on the next
  spawn (grok `--effort`, claude `--effort`/`--autocompact`, cursor
  parameterized `--model`, codex `-c model_reasoning_effort`). Empty
  `/effort` opens the list only when that kind has a real effort flag.
  Bare `/context` always opens the shared size catalog; apply is claude
  `--autocompact` / cursor brackets only — grok/codex get an honesty
  note (no invented argv). Refresh is off the UI thread — never
  forwarded as a headless chat prompt. The TUI overlay does not dump the
  catalog into the transcript. The under-input strip shows the same
  session `provider / model` as `/status` (plus tok/cache and honest
  workspace kind: `answer-only` / `dir …` / `git …`). Transcript user rows are `>` plus a right-aligned local clock;
  assistant text has no `You` / `atr` chip. `/` opens an atr-local command menu; ↑/↓
  in the composer walk input history. PgUp/PgDn page the transcript by the
  viewport (mouse capture stays off). Enter while a turn is busy parks
  composer lines locally (FIFO); host slashes still run. After idle, the
  oldest parked line sends like idle Enter — not to the live CLI stdin.
  Ctrl+C quits atr (same as `/quit`);
  Esc dismisses overlays; with none open and a turn busy, Esc interrupts it
  and resumes the same session with any parked lines (§8). Other `/…` lines may be proxied. `/cli`
  opens the provider's own interactive TUI. A full PTY host of the vendor
  TUI is out of scope: atr still spawns print-mode / `exec` / `run` per
  turn.
- **MCP:** `atr mcp` is stdio (local agents or SSH). Streamable HTTP is
  `POST /mcp` on the existing listener (localhost by default; Tailscale bind
  is optional). HTTP requires a bearer token from `mcp.token_env` (default
  `ATR_MCP_TOKEN`) or `mcp.token_file` (0600). atr never prints the token.
  Tools enqueue (`add_task` with optional title, workspace git/dir/none, output, `check_only`, `idempotency_key`, `files`), `wait_task`, `get_result`
  (text, diff, PR URL), list, status (timeline + last output), steer, cancel,
  list repos/providers, usage, doctor, and read-only `config_get` (secrets
  redacted). Resources: `atr://status`, `atr://dashboard`. Config cannot be
  changed over MCP. Serve must be running for work to dispatch.
- **Telegram** lives inside `atr serve` (long-poll, no webhook): `/status`
  `/tasks` `/task` `/add` `/cancel` `/retry` `/usage` `/shadow` `/pause` `/resume`
  `/providers` `/enable` `/disable` `/config` `/repos`. `allowed_chat_ids` is required.
  Destructive commands confirm via an inline button. `/pause` stops GitHub,
  shadow, and inbox intake. `/add` is answer-only.
- **Inbox:** drop a `.toml` / `.json` file into a `[[source]] kind = "inbox"`
  directory. atr moves it to `accepted/` or `failed/` and writes
  `results/{key}.json`. Files larger than `max_prompt_bytes` (default 256 KiB)
  go to `failed/` with an error.

`[[source]]` entries override the default for that kind only. Empty
`[[source]]` keeps current behaviour: GitHub if `[github].enabled`, MCP/CLI/HTTP
always, Telegram if enabled, inbox off.

Per-task **output**: `reply` (default, deliver to the source), `pr`,
`issue_comment`, `branch`, `patch`, `text`, `webhook`. Git workspaces use a
worktree. Dir workspaces edit in place; atr asks the CLI to stay inside the
folder where the CLI supports it (best-effort; prompt files live in the state
dir, not `.atr/` in the user's folder). None workspaces answer in text only.

A new message for a running task is queued and never cancels or supersedes the
live run, unless the sender asks to interrupt (see §8).

## 2. State (SQLite, WAL)

`tasks(key, repo, issue, status[queued|running|waiting|done|failed|held], provider, session_id, worktree, created, updated, finished_at, workspace_kind, output_kind, output_spec, source_kind, result_text, result_diff, result_pr_url, deps, retry_attempt, retry_next_at, retry_reason, hold_reason, hold_notified)`
Human output (`atr tasks`, `atr status`, Telegram `/tasks` / `/status`) maps stored `waiting` to `idle` for finished, resumable sessions. JSON, MCP, and the DB keep `waiting`.
Opening an older DB `ALTER`s these columns in and backfills: empty `repo` →
`workspace_kind=none`, else `git`; `output_kind=reply`; `source_kind=github`
when `issue` is set, else `cli`. New retry/hold columns default to 0 / empty.
Existing rows keep their keys and status. `held` means an `after` dependency
failed or vanished; it is not started until a human `atr retry`s or sends a
new message. Transient provider retries keep `status=queued` and persist
`retry_next_at` so a serve restart still waits. A serve-owned in-flight
run cut off only by `atr serve` going away is finished as `restarted` and
the task is re-queued (`[restart] resume`). On a stop (SIGTERM, Ctrl-C)
`atr serve` does that itself before it kills the agent CLI
(`scheduler::stop_runs`, exit code `-15`), any number of times per task. After
a death the next start does it (`recover_restart_orphans`, exit code `-2`),
once in a row; a second death, a missing worktree, or a prepare/setup failure
found at start still fail as orphans.
`task_sessions(task_key, provider, session_id, updated)` — resume id for this provider only.
`shadow_results(...)` — local-only comparison rows (diff, diffstat of every changed/untracked file, tests, verify, tokens, cost, cache hit). Tasks have a `shadow` flag.
`verify_results(run_id, command, passed, exit_code, output)` — post-success check commands from `[verify]`.
`provider_limits` / `provider_state.quota_reset_at` — 429/limit events and CLI-reported reset.
`runs(id, task_key, provider, model, pid, started, ended, outcome, last_event_at, exit_code, session_id, handoff, owner_pid, owner_started)`
`owners(pid, started, kind, heartbeat)` — live `serve` / `tui` processes. Opening an older DB `ALTER`s owner and retry/hold columns in additively (`CREATE TABLE IF NOT EXISTS` / `ADD COLUMN` with defaults); either feature's DDL can run first on a v0.1.31 `state.db`.
Schema version (`PRAGMA user_version`, #283): `Db::open` migrates an older db in one transaction and copies it to `<db>.schema-<n>.bak` first; a db newer than the binary is refused (`SchemaTooNew`), or opened read-only under `--allow-newer-db` for `doctor` and the read commands.
`messages(id, task_key, body, source, received, consumed_by_run)` — FIFO queue per task.
`events(id, run_id, recorded, kind, raw_json)` — assistant / tool / result lines used to build a handoff.
`usage(run_id, input, cache_read, cache_write, output, cost_usd, cost_kind[est|plan], raw_json)` — one row per run (upsert). Subscription CLIs with no dollar figure use `plan`; a reported estimate is `est`. Opening the DB backfills empty `cost_kind`, recovers a Grok cost from `raw_json` when possible, and canonicalizes Grok usage-window names.

`atr tasks rm` and `atr gc --tasks` delete finished, failed, cancelled, or
`needs_attention` task rows and their sessions, runs, turns, events, and
messages. Running and queued tasks are refused.

## 3. Workspace

By default (`[cache] worktree_pool = true`) each repo+provider reuses a fixed
slot `{worktree_root}/{repo}/.atr/wt/{provider}-{n}` (`n` is
`0..max_parallel-1`). The CLIs embed cwd and git info in their system prompt,
so a stable path keeps the first-run prefix cacheable. Each slot has one
owner task id in `pool_slots`, claimed in a single write transaction. A live
owner is never checked out by anyone else; the new task takes another slot
or waits. Ownership is dropped when the owner is finished, failed, cancelled,
or otherwise idle (`waiting`, shown as `idle`). A queued continuation (retry, follow-up,
restart resume) keeps its slot. Between different tasks the slot is reset
(`checkout -B`, `reset --hard`, `clean -fd`). Same-task continuations
(follow-ups, stall retry, session fork, resume) skip the reset even if HEAD
is detached. `atr gc` never deletes pool slots.

`[cache] worktree_pool = false` falls back to one worktree per task key at
`{worktree_root}/{repo}/{key}`. `.atr/` is in each worktree's
`.git/info/exclude`. Results can be posted as an issue comment + PR when
GitHub intake is on.

## 4. Providers, fallback, parallelism

Provider order lives in config. It is **not hardcoded**. Edits apply on
`SIGHUP`/reload or restart. Running tasks keep the provider they started on.
Shipped example order: claude, grok, cursor, codex (agy is a first-class
kind, added when detected). Codex must select the
ChatGPT-plan provider via a profile or `-c` overrides when the user's Codex
config points at a local custom-model gateway.

| Provider | Headless | Resume | Notes |
|---|---|---|---|
| Claude Code | `claude -p --output-format stream-json --verbose --permission-mode <mode>` | `--resume <sid>` | `permission_mode` is TOML (example: `bypassPermissions`). Without it, headless Claude cannot edit files. |
| Grok Build | `grok --prompt-file=… --output-format streaming-json --always-approve --cwd <wt>` | `-r <sid>` | New sessions use `--session-id <uuid>` so a stall can resume. |
| Cursor CLI | `cursor-agent -p --force --output-format stream-json` | `--resume <chatId>` | Needs the desktop session (login keychain). |
| Codex CLI | `codex exec --json -C <wt> -s workspace-write -m <model> -c approvals_reviewer="user"` | `codex exec resume <uuid>` | ChatGPT sign-in. Example override: `-c model_provider="openai"`. The reviewer pin keeps the automatic approval review default of codex-cli 0.180 off (#637); an operator `approvals_reviewer` choice wins. Non-OpenAI `base_url` providers also default `-c web_search="disabled"` (#689); an explicit `web_search` override wins. |
| OpenCode | file prompt + `opencode` | session id | Preset keys stay in `shadow.env`. |
| Antigravity CLI | `agy --output-format stream-json --input-format stream-json --dangerously-skip-permissions` (stdin `user` event) | `--conversation <id>` | Personal Google accounts. https://antigravity.google/docs/cli/headless |

Selection: walk the list. Skip a provider that is disabled, in cooldown, or
full (`max_parallel`). The first match takes the task. Extra parallel tasks
spill to the next provider. Fail over on: limit or 429, auth error, 5xx after
retries, a stall kill, or a result with non-empty `permission_denials` /
unfinished work (`needs_attention`, not success). A task sticks to one
provider and **that provider's** session (`task_sessions`). Switching never
passes `--resume <other-provider-id>`.

A provider switch (or a lost session) gets a config-capped handoff after the
stable prefix and task header: last assistant text from stored events, git
status / diffstat / truncated diff (including untracked via
`git diff --no-index`, no leftover `git add -N`), commands and failing test
output. Stored per run; `atr tasks <id> --verbose` prints it.
`[handoff] max_bytes` / `include_diff` are TOML.

At startup serve logs each CLI's version and records it in
`cli-versions.json`; nothing is pinned or blocked. Over SSH a locked login
keychain makes doctor show that recorded version instead.

## 5. Caching

atr never talks to vendor HTTP APIs. Cache hits come from official CLIs
only. The CLIs do prefix reuse natively (Claude Code sets cache_control;
Grok/Cursor cache server-side; OpenCode/Ollama via a stable prefix +
`keepAlive`). Runner rules:

1. **Resume, send only the delta.** Store `session_id`; follow-ups use
   `--resume` and `render_resume` (new messages + optional handoff). The
   system prompt, `AGENTS.md`, and provider preamble are **not** re-sent
   on resume. Grok's id only appears on the final result, so a new Grok
   session is started with `--session-id <uuid>` and that id is recorded
   immediately.
2. **Byte-stable prefix** (enforced by `atr doctor --cache` and a per-run
   hash), written to `{worktree}/.atr/system.md` (OpenCode: the state-dir
   path below) and handed to each CLI's system-prompt slot when one exists:
   - Claude: `--append-system-prompt-file` (the path)
   - Grok: `--rules` with the file's text. Grok Build 1.0.89 `--help` is
     `--rules <RULES>` ("Extra rules to append to the system prompt").
     `--append-system-prompt` is an alias of that flag. There is no
     rules-file flag (`--rules-file` is an error; `--prompt-file` is the
     task prompt). atr reads `system.md` and passes those bytes as one
     argv element. `Command` does not run a shell, so `$`, backticks and
     newlines stay literal. Text longer than one OS argument (Linux
     `MAX_ARG_STRLEN`, 32 pages) is refused before spawn. A
     `system_prompt_flag` other than `--rules` or `--append-system-prompt`
     is still the path. Grok keeps the rules in the session, so resumed and
     forked turns send none (#625). A `plugin = true` Grok starts new
     sessions over `grok agent stdio`, which has no `--rules`; there the
     prefix stays at the top of the prompt.
   - Codex: `-c model_instructions_file="…"` (replaces Codex's built-in base
     prompt; an operator `model_instructions_file` override wins)
   - OpenCode: first `--file` (OpenCode 2.x has no `--system`), from
     `<state dir>/prefix/<provider>/<sha256>.md` rather than the worktree.
     OpenCode puts the attach path into the message text, so one path per
     provider and prefix content keeps the bytes equal across pool slots and
     tasks (#628). Files there unused for 7 days are removed.
   - Cursor: no slot; prefix stays in the prompt file
   - Antigravity (`agy`): no slot (#524). It has no system-prompt flag; an
     `always_on` rules file in the workspace (`.agents/rules/`) is cut off
     past 24 KB, and its cache does not reach across conversations, so the
     prefix stays at the top of the prompt. `system_prompt_flag` is ignored
     for agy (`providers::has_system_prompt_slot`).
   - **Stable, hashed, must be byte-identical for every task on a provider:**
     system/append-prompt file + repo `AGENTS.md` (left out when the CLI
     loads it itself, `native_agents_md`) + the provider contract block +
     the task header *template* (field order only).
   - **Variable, after `----- atr variable -----`:** Task key, Worktree,
     Repo, Issue, timeout, optional Shadow mode, optional Provider handoff,
     then Messages. First runs with a slot send this tail only.
   - Hash (SHA-256) is stored on the run. A change between runs of the
     **same session** is a cache miss: warn in the log and `atr shadow report`.
   - Same tool set and CLI flags for every run of a provider.
3. **Provider affinity + cache window.** Retries and follow-ups stay on
   the same provider and session. Runnable tasks whose last run is still
   inside `cache_window` (Claude 5m, others 60m unless overridden) are
   scheduled first. Remaining queued work for the last-used provider is
   batched next.
4. **Worktree pool.** Stable cwd/git in the CLI system prompt. See §3.
5. **Ollama via OpenCode.** Long `keepAlive` (default `24h`) is written
   to `opencode.json`. At most one inflight task per Ollama model.
6. **Honest metrics.** Headline hit% is `cache_read / denom` for runs
   with prompt tokens ≥ `[cache] headline_min_input` (default 40k).
   First-run and resume rates are reported separately. Short runs are
   shown but excluded from the headline. Claude-style denom =
   `input + cache_read + cache_write`. Codex-kind `input` is stored
   uncached; denom = `input + cache_read`. agy `input_tokens` already
   exclude cache reads (denom = `input + cache_read`, no cache write); a
   run's tokens are the sum of its finished `step_update` usages, since
   `result.usage` is the conversation's running total (#524).

`atr doctor --cache` renders two tasks/handoffs and asserts the prefix is
byte-identical and before any variable content.

## 5b. Cleanup

`[log] path / max_bytes / keep` rotates atr's own log by size and count (no
ANSI colour in the file). `[gc]` (and `atr gc [--dry-run] [--force]
[--older-than <dur>] [--history-older-than <dur>] [--tasks]`):

- A task's own worktree when the task ends (`on_task_end`, #282): removed
  at once when it is clean and its work is delivered. `needs_attention`,
  `held`, dirty and undelivered trees stay.
- Worktrees of tasks `waiting`/`failed`/`done`/`cancelled` older than
  `worktree_retention`. Skip dirty trees unless `--force`. Never prune a
  shadow worktree younger than `shadow_min_age`. The task is read again
  under the tree gate right before its tree goes; the gate is also a lock
  file beside the state db, so a separate `atr gc` process and the serving
  one take turns (#554).
- Pool slots unused for `pool_idle_days`: removed when clean and not held;
  otherwise only git-ignored build output under `pool_clean` goes. Then
  `git gc --auto` in the repo.
- Delete `events` older than `event_retention` and finished `runs` older than
  `run_retention`. **Keep `usage` rows** so aggregates survive.
- `--tasks` deletes finished/failed/cancelled task rows (and their history).
  `--status failed|done` and `--repo` narrow the set. Running tasks are
  skipped.
- CLI session files only when `session_files = true`, only under known
  per-kind directories, and only files whose name contains a finished
  session id.

Daily automatic gc inside `atr serve` at `[gc] daily` (local `HH:MM`,
default `03:00`), and at once when free space is below `[gc] min_free_gb`.

Once `[log] path` is set, the LaunchAgent template must **not** capture
stdout/stderr to unrotated `~/Library/Logs/atr*.log`. The shipped plist runs
`~/.config/atr/atr-serve.sh` (sources `shadow.env`, then the optional host file `serve-env.sh`, then `exec atr serve`),
sends stdout to `/dev/null`, and keeps only a boot-error file for crashes
before `init_tracing`.

## 6. Usage logging

- Claude `result` event: `total_cost_usd` (estimate on a subscription),
  `usage.input_tokens`, `cache_read_input_tokens`,
  `cache_creation_input_tokens`, `output_tokens`, `num_turns`, `session_id`.
- Grok result: `usage.{input_tokens (uncached), cache_read_input_tokens,
  cache_creation_input_tokens, output_tokens, reasoning_tokens}`,
  `modelUsage.*.costUSD`, `total_cost_usd`.
- Cursor: `usage.{inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens}`.
- Codex `--json`: `thread.started{thread_id}` (session id), then
  `turn.completed{usage:{input_tokens, cached_input_tokens, output_tokens}}`.
  `input_tokens` includes cached; store uncached = input - cached. No cost
  field on a ChatGPT plan.

Reported usage is optional and per-provider (`claude_stream` / `grok_billing`).
Manual `[[provider.quota]]` still applies. `atr status` shows both.

**Quota-aware choice:** `[[provider.quota]]` rolling windows (usd/tokens/runs);
skip new tasks at threshold or in a reported limit/reset; existing tasks stay.
`display_timezone` labels times and groups usage days. `[ui] timezone`
(IANA) overrides it when set; invalid names fall back to the host local zone
and `atr doctor` warns.

## 7. Watchdog

`[provider.health]`: no first stdout within `startup_timeout` is Unavailable
(handoff, no resume). After output, no event for `heartbeat_timeout` is a
stall **unless** the process tree still shows CPU/IO or the worktree has
recent file mtimes (long-running children the agent started). Then atr
extends the heartbeat instead of killing. Timeout is per provider
(`heartbeat_timeout` or `[provider.health] heartbeat_timeout`); there is no
per-task override. A real stall resumes up to `stall_resumes`, then handoff
+ `unhealthy_cooldown`. SIGTERM, grace, SIGKILL the process group. Spawn
failure and connection errors are Unavailable. If every provider is cooling,
the task stays queued.

A stall marks the provider degraded for a short configurable window; the flag
clears when that window expires and on the next successful run.
`atr cancel --force` does not cool the provider.

Stall, cancel, the run cap, **and a normal CLI exit** kill leftover descendants.
The CLI runs in its own session, and what is left of that session counts as a
descendant: a dev server a tool shell started in the background and left
(no parent link to the CLI, another process group) is stopped with the run,
so it does not reach the next task in that worktree slot. The Grok stdio
session gets the same cleanup. The session rule is for a CLI atr started
itself, checked by the start token taken at the spawn: once the pid holds
another process its session is left alone. A pid a host's runner lock names
is followed by its process tree only. Only a process that called `setsid` itself
and was never seen while its parent lived is out of reach.

Wall-clock cap (`run_timeout` per provider, default `90m`); per-task and
`[labels.<name>]` overrides (task > label > provider). Hitting the cap is
outcome `run_timeout` / skip reason `wall_clock_cap`, not `stalled` and not
usage `limit`. Same-session resumes share `stall_resumes`. A pinned provider
does not overflow on cap exhaustion unless `overflow_on_cap` is set. Proof
lanes also stop early as `proof_hard_fail` after a `60s` grace when
evidence (`lanes.txt`) records a hard flow failure (`stopped on <flow>`). Orphan
sweep at startup: runs marked running whose pid is gone → failed.

## 8. Message queueing

New message for a running task is appended to `messages` and, by default,
never interrupts. When the run ends, all pending messages are joined into one
`--resume` turn. `--force` (explicit, logged) is the only way to cancel a live run.

**Interrupt and continue** is opt-in: `steer_task` with `interrupt: true`,
`POST /tasks/:key/messages` with `"interrupt": true`, `atr submit --interrupt`,
or Esc in the TUI. atr enqueues the message, marks the live run `interrupted`,
and kills its process group (in-process slot, else the open run's pid from the
DB, so stdio `atr mcp` can interrupt a run owned by `atr serve`). The scheduler
then applies no cooldown and no failover: it keeps the provider session and
queues a resume turn whose first message is a fixed "your previous turn was
interrupted … continue your unfinished task" preamble, followed by the pending
messages. With no pending message the task goes to `waiting`.
Graceful cases: a provider with no resume support (`resume_flag` empty and not
codex/opencode) is never killed (`not_resumable`; the message just waits); a
run that never reported a session id (or a fresh atr-chosen Grok id the CLI
never confirmed) has its messages unconsumed, so the fresh run sees the
original request plus the new message, with the usual handoff.

## 9. Notifications

Telegram bot inside `atr serve` (long-poll, no webhook). Batched, rate-limited
alerts for done / needs_attention / failover / quota skip. Daily summary at a
configured local time. Never send tokens, env vars, or full prompts.
`display_timezone` (overridden by `[ui] timezone` when set) labels every clock. The agent posts on the GitHub issue
when GitHub intake is on.

## 10. Shadow mode and verify

**Shadow mode** (`[shadow]` + per-task flag): no GitHub writes, no
notifications; optional read-only poller; `atr shadow report` (includes a
short diffstat). Concurrent shadow cap defaults to 1. Agents do not see
`GH_TOKEN` / `GITHUB_TOKEN`; the poller/clone uses `shadow.gh_token_env`
(default `ATR_SHADOW_GH_TOKEN`). Shadow worktrees set `pre-push` +
`pushurl=no_push`. `shadow.repo_path` is cloned or fetched from `shadow.repo`
when missing.

**Verify before done** (`[verify]`): after success, run configured (or
optionally detected) checks in the worktree; one same-session follow-up on
failure (`max_retries`, default 1; a no-shell provider gets
`no_shell_extra_retries` more, default 1); otherwise `needs_attention`.
Triage tasks skip verify (suggest-only).
No-shell providers (`Provider::has_shell() == false`: OpenCode without
`allow_shell`) also get `[scratch]` cleanup (`scope = "no_shell"` by default),
a blocking main-checkout guard (other providers: warning only) and a fresh
session on `atr retry` (other providers resume). Every provider gets `PWD` =
worktree, atr-owned commit/push/PR, honest no-ops, and sanitized
`issue_comment` output capped at GitHub's 65,000-character limit.
`[verify] protect_tests` restores baseline test files before checks. The baseline is the base branch, or the PR head named in a proof-lane key when that commit is in the repo, or the pull request head a proof lane was reset to (atr asks GitHub before every start of the lane and keeps the commit under `refs/atr/proof-start/<key>`; a kept tree is read before every run for which the head is known: one whose HEAD holds the pull request head keeps or gets the note at that head, any other is reset to the head first; when the key names no commit and GitHub cannot be asked, there is no head to compare with and a kept tree runs as it is, with the log line that says so). Test files the base branch itself changed, brought in by a fast-forward or merge during the run, are not counted, and the restore uses its own index file so nothing is staged. A proof lane whose pull request or issue is already merged or closed is refused before it gets a worktree. Same-session retries after a wall-clock cap snapshot test files before the retry run so pre-existing branch divergence is not flagged as `tests_modified`. A proof lane is also diffed, before it starts and after it finishes, against the head under test (the commit in the key, else the recorded pull request head, else the commit the worktree is already on; a kept tree that was never reset is not compared with the base branch). The commit is pinned before the agent runs. Any tracked change that is not a test file (modified, deleted, added or staged, plus a new untracked file under a source directory that is not build output) ends the run `needs_attention` with `source_modified`, and a tree that already differs is not started. Test-file changes stay on `protect_tests`.
Opt-out: `atr:tests-ok` or `--tests-ok`. `[checklist]` keeps
`.atr/checklist.md` in the variable prompt (prefix unchanged).

## 11. Service

Two LaunchAgents in the **GUI (Aqua) session** so Cursor can use the unlocked
login keychain: `dev.atr.serve` (`ATR_ROLE=worker`, runs tasks) and
`dev.atr.hub` (`ATR_ROLE=hub`, assigns work, own config `hub.toml`, own state
folder). Both plists exec `atr-serve.sh`, which sources
`~/.config/atr/shadow.env` so tokens stay out of the unit, then the optional
host file `~/.config/atr/serve-env.sh` (both with `set -a`, so plain
`KEY=value` lines are exported). Linux: systemd
`--user` units `atr.service` and `atr-hub.service`. `atr service install`
writes and loads these names, on a single host too (`--role both` keeps one
process). Restart and upgrade go worker first, hub last, and wait for an idle
worker (`src/idle.rs`). Pass `--legacy-label <old-label>` to boot out the
LaunchAgent of an older product name before installing. Both plists set
`ExitTimeOut` 60 (launchd waits that long after SIGTERM before SIGKILL; 60 is
the most it applies, and without the key it is 5 seconds) and
`ThrottleInterval` 10 (the least seconds between two starts of a service that
keeps exiting); `atr doctor` warns about an installed plist without them.

## 12. Tests and CI

Tests use fake CLI scripts that emit the real JSON shapes. CI: rustfmt,
clippy, test, cargo-deny, and gitleaks. A test run cannot reach a live atr or
write into the checkout: cargo starts every test binary through
`tests/run-isolated.sh` with an empty `HOME`, and CI fails when the checkout is
not clean after the tests (details in `skills/atr-dev/SKILL.md`). The task prompt goes through a file
or stdin. Grok's standing rules are the exception: `--rules` is the text of
`system.md`, one argv element.

## 13. Alternatives considered

**pi** (coding agent, MIT). Lean harness with JSON/RPC modes and many
providers. **Rejected as the core.** Third-party harnesses that reuse Claude
Pro/Max OAuth are billed as extra per-token usage, and copying Claude Code's
keychain token is outside Anthropic's terms. Cursor has no login route in pi.

**DeepSeek Harness** (`dsh`, MIT). Plugin-based, JSONL sessions. **Rejected.**
Headless mode is one-shot; Claude needs an API key; there is no Cursor
subscription route.

**Verdict:** only the official CLIs (claude, grok, cursor-agent, codex,
agy, plus OpenCode for extra models) stay inside the plans, so atr drives
them directly. Ideas worth borrowing: a small tool set and a stable system
prompt (cache warmth); per-session JSONL persistence.
