# How atr works

Friendly day-to-day steps live in the [README](../README.md). This page is the
technical companion: providers, caching, the driver, MCP tools, and CI.

Architecture and state-machine detail: [DESIGN.md](DESIGN.md).
Config keys and file paths: [CONFIG.md](CONFIG.md).
GitHub tokens and `gh`: [GITHUB.md](GITHUB.md).

## Providers

A `[[provider]]` block can be just `name` + `kind`. CLI path, flags, and
`reported_usage` are filled from the kind. Order in the file is the failover
order. A task is picked in this order: a strict model pin (always, even
outside a class list), then the Telegram assistant list for a `tg<chat>` task
(unchanged), then the driver role / task provider / soft hint (`provider:` or
`--provider`; skipped when it sits outside a strict class list, and allowed
to win when it sits inside one), then a label class list
(`[labels.<name>] providers` on a label the task already carries; `needs:`
still filters it; a strict list never falls through, a non-strict list does
when nothing on it can run), then the TUI list, then this global order.
Failover stops at the end of a strict list. A task with two class labels
(two `[labels.<name>]` blocks that each name a provider list) never starts:
it is `needs_attention` with reason `more than one class label: a, b (one allowed)`,
which `atr status` and the dashboard show like any other reason. `atr add --labels`,
`POST /tasks` and MCP `add_task` reject that set up front. On a hub, an intake
label may be the class label (`atr:test`, `atr:code`): the claim keeps it, and
the end of the cycle removes it so the next poll does not claim the same issue
again. Runnable order is label
`priority` (lower first, unset counts as 0), then cache window, then
same-provider batch, then age. A bare `atr` / `atr tui` / `atr ask` follows
the session pin, then `--provider`, then any class list, then optional
`[tui] providers`, then this list. Serve
never auto-dispatches `cli-*` TUI sessions. TUI and serve share `state.db`:
each process registers as an owner (pid + start token) and stamps the runs
it starts, and each spawned agent CLI records its own OS start token alongside
its pid (`runs.pid_started`). `reap_orphans_at_start` and `reconcile` skip a run whose owner
is still alive (including a `held` or retry-waiting row); for a dead owner,
orphan kill verifies the recorded CLI start token before tree-killing (a
mismatched token means the PID was reused so the unrelated process is left
alone and the run is closed; a live PID whose identity cannot be checked, such
as a migrated row lacking a token, is never killed and keeps the run open:
the task waits in `needs_attention` with its worktree held until that process
exits). After a serve restart, `recover_restart_orphans` re-queues a
task whose in-flight turn died only because serve exited (process gone, or
exited and not yet collected, worktree still present, a run had started) and prepends a recovery note on
the next resume. That restart counts as the one automatic re-queue:
`[selfheal]` then marks a second death `needs_attention` instead of looping.
A missing worktree or a dead PID with no prior resume is re-queued once
(`outcome=reaped`). Killing a live agent while serve is still running is
closed by the supervisor as `outcome=failed` and is not reaped; the reaper
covers orphans after a serve death. When the service manager stops serve
(launchd or systemd: a reboot, a logout, a forced restart) it sends SIGTERM,
and serve ends the agent CLI of every running task with its child processes
before it exits; the worktree stays, and the next start queues the task again
as above. On a Mac the next start is the next desktop login, which needs
automatic login on a machine nobody logs in to
([INSTALL.md](INSTALL.md#headless-mac)). atr's own commands do not cause that
restart while there is work: `atr upgrade`, `atr rollback`,
`atr service restart`, `atr service install` and `atr service upgrade` refuse while the worker has a
running task, a queued task or an open session (a run that has not ended and
whose owner is alive), and restart the worker before the hub when they go
ahead. `atr upgrade` saves every state db of the host first (the worker's and
the hub's) and `atr rollback` restores them; the new atr copies a state db
beside itself before it migrates it, and an atr that meets a state db of a
newer schema refuses it instead of writing to it
([hub-and-workers.md](hub-and-workers.md#upgrade-order)). A task that a stop of `atr serve` interrupts is queued
again before its agent CLI is killed, and one that a death of `atr serve` left
open is queued again once at the next start
([CONFIG.md](CONFIG.md#serve-restart-recovery)). `[restart] resume = false` turns restart
recovery off; self-heal still re-queues a dead serve-owned process once unless
`selfheal.reap = false`. `atr selfheal status` and
`~/.local/state/atr/health.json` show the last checks.
When `[host] runner_lock_path` is set, the end of a task and serve shutdown
stop the dev server attributed to that task and remove the lock directory if
this task owns it. A stale lock (dead pid, or an owner task that is terminal or
gone) is cleared on the status, self-heal, and gc passes. An empty path is left
unset.
When a task ends (success, failure, cancel or timeout), atr removes the task's
own worktree if it is clean and all of its work is delivered
(`[gc] on_task_end`). A tree with uncommitted files or unpushed commits, and
the tree of a `needs_attention` or `held` task, stays. Pool slots are reused
instead: the daily gc run (`[gc] daily`, default `03:00`) removes a slot only
after `[gc] pool_idle_days` without use, when it is clean and no task holds
it. The task branch stays in the repo either way, and a follow-up continues on
it. See [CONFIG.md](CONFIG.md#cleanup-gc).
New starts — after `[retry]` backoff, `after:` deps, and the
`[host]` gate — go through `try_start_run` so `max_parallel` counts live
owned open runs across processes in a `BEGIN IMMEDIATE` transaction
(TUI turns share the cap and wait / show `provider at limit`). The TUI
`· serve` marker reads a live `serve` owner or the serve pidfile, then
the user-service check. The TUI is the provider CLI
with atr as the proxy (token cache / session reuse). Host chrome is
slashes, pickers, and the transcript layout — atr does not invent chat
replies. A dead or never-started run (`outcome` NULL, PID gone) is
reclaimed so pending messages can run; the assistant bubble is the latest
run only (never an older `tasks.result_text`). Catalog junk such as
`Available` is rejected on spawn, not only the picker. Default task key
`cli-default` is the in-process session (not a
model) and is omitted from the title. Mouse capture is off so the
terminal can select/copy. PgUp/PgDn page by the viewport; a dim
divider under the transcript shows `↑ scrolled` when follow is off. The TUI is a session host:
`/provider` and `/model` are atr-local pickers (`/model` sets that
provider's session `--model` override; switching `/provider` restores
the other provider's last session model; never a chat turn; the TUI
overlay does not dump the catalog into the transcript). The under-input
strip stays in sync with the session provider/model (`/provider` and
`/model` are the switchers; `/model` lists real CLI ids — never
`Available` / help prose; Claude seeds documented full ids only
(`claude-sonnet-5-5`, … — never `opus` / `sonnet` / `[1m]` crumbs);
Grok strip/picker use a real catalog id, never `Available`;
Codex reads `~/.codex/models_cache.json` slugs (chat ids only —
not `codex-auto-review`);
host `/provider` `/model` `/effort` `/context` `/repo` stay off the transcript).
`/effort` and `/context` are per-provider session knobs (next spawn argv
only). Empty `/effort` opens the list when that kind has a real effort
flag; other kinds get a “not supported” note. Bare `/context` always
opens the shared size catalog; apply is claude `--autocompact` / cursor
model brackets only — grok/codex get an honesty note (no invented argv).
The under-input strip and `/status` show the real workspace kind
(`answer-only`, `dir <path>`, or `git <name|path> [@ branch]`), never
process cwd when the session is answer-only. `/repo` picks a config git
root (serve optional; `[[repo]]` plus one-level git children of a
shorthand `repo_path` mega-folder), `/repo .` the cwd git root,
`/repo none` answer-only. The next provider turn's cwd is that workspace
(not leftover `_none/<session>`).
User turns are prefixed `>` with a right-aligned local clock; replies have no role chip. Tracing INFO never paints
on the TUI composer — it goes to `[log] path` (or
`~/Library/Logs/atr/atr.log` / `~/.local/share/atr/atr.log`).
Enter while a turn is busy parks composer lines locally (FIFO); host
slashes still run. After the turn finishes, the oldest parked line
sends like idle Enter (not a second spawn mid-turn). Ctrl+C quits atr. Esc dismisses menus; with
none open during a busy turn, Esc interrupts it: parked lines (if any) go as the next message and
the same session resumes with a "continue your unfinished task" preamble.
`/new` `/quit` `/status` `/help`
`/cli` `/repo` stay in atr; other `/…` lines may be proxied. `/cli` opens the
vendor TUI.

`atr init` and `atr providers detect` look on `PATH` and common install dirs
(`~/.local/bin`, `~/.claude/local`, `~/.cursor/bin`, `~/.opencode/bin`,
Homebrew, …) for `claude`, `grok`, `cursor-agent`, `codex`,
`agy`, `opencode`, and the Chinese vendor CLIs (Kimi Code, Qwen Code,
ZCode, DeepSeek, MiniMax, MiMo Code). For each installed binary they print
the version and a cheap signed-in probe (no paid API call). If you are not
signed in they print the exact login command. If the macOS keychain is
locked (typical over SSH) they print `unverified (keychain locked)`. Vendor
CLIs are interactive only — atr has no kinds for them; add the model through
OpenCode.

When OpenCode is installed, detect lists signed-in providers and
`opencode models`. Init lets you pick which to add (presets or a
`provider/model` id), including Ollama/spark if they are already in
`opencode.json`. Default order is subscriptions first, then OpenCode.
`atr init --yes` writes the subscription blocks (enabled only when
detected and signed in) plus those OpenCode picks.

| Provider | CLI | Kind |
|---|---|---|
| Claude Code | `claude` | `claude` |
| Grok Build | `grok` | `grok` |
| Cursor CLI | `cursor-agent` | `cursor` |
| Codex | `codex` | `codex` |
| Antigravity CLI | `agy` | `agy` (Gemini quota walks `fallback_models`, `claude-sonnet-5-5-medium` then `claude-opus-5-5-medium`, before the provider cools) |
| OpenCode | `opencode` | `opencode` |

OpenCode covers Ollama and the Chinese providers (Kimi/Moonshot, Qwen/DashScope,
DeepSeek, Z.ai GLM, MiniMax, Xiaomi MiMo) plus local spark. **Any model
OpenCode supports works with atr by its `provider/model` id.** Presets
(`atr providers add kimi`) are shortcuts only. Claude, Codex, Cursor, Grok,
and Antigravity stay on their own CLIs.

After each add: `atr doctor`, then a tiny task (`atr serve` must be running):

```bash
atr doctor
atr submit smoke --body "reply with the word ok and do not edit files" --repo ~/src/my-repo
atr tasks smoke
```

### Claude, Grok, Cursor, Codex, Antigravity

| CLI | Sign in | Add |
|---|---|---|
| Claude Code | `claude` on the desktop | `atr providers add claude --kind claude` |
| Grok Build | `grok` | `atr providers add grok --kind grok` |
| Cursor CLI | Cursor app (keychain) | `atr providers add cursor --kind cursor` |
| Codex | `codex login` | `atr providers add codex --kind codex` |
| Antigravity CLI | `agy` (Google sign-in; SSH prints a URL) | `atr providers add agy --kind agy` |

### OpenCode (any provider/model)

1. Install OpenCode ([docs](https://opencode.ai/docs)).
2. Sign in: `opencode auth login` then `opencode auth list`.
3. List models: `opencode models` — copy a `provider/model` id.
4. Add it: `atr providers add my-oc --kind opencode --model moonshotai/kimi-k2.6`

Shortcut: `atr providers add kimi` asks for `MOONSHOT_API_KEY` only (stored in
`~/.config/atr/shadow.env`, never in config) and writes `preset = "kimi"`.

| Name | Sign-in / key | Example model | Shortcut |
|---|---|---|---|
| Kimi (Moonshot) | `opencode auth login` → Moonshot, or `MOONSHOT_API_KEY` | `moonshotai/kimi-k2.6` | `atr providers add kimi` |
| Qwen (DashScope) | `DASHSCOPE_API_KEY` or custom OpenAI-compatible | `qwen/qwen3.5-plus` | `atr providers add qwen` |
| Z.ai GLM | `opencode auth login` → Z.AI | `zai/glm-4.6` | `atr providers add glm` |
| MiniMax | `opencode auth login` → MiniMax | `minimax/minimax-m2.5` | `atr providers add minimax` |
| DeepSeek | `opencode auth login` → DeepSeek | `deepseek/deepseek-chat` | `atr providers add deepseek` |
| Xiaomi MiMo | `MIMO_API_KEY` + custom `opencode.json` | `xiaomi/mimo-v2-flash` | `atr providers add mimo` |
| Ollama (local) | no key; `ollama serve` at `http://127.0.0.1:11434` | `ollama/llama3.2` | `atr providers add ollama` |
| spark (local) | custom OpenCode URL `http://127.0.0.1:8091/v1` | `spark/deepseek-v4-flash-0731` | `atr providers add spark` |

Older Spark-via-Codex: `atr providers add spark --kind codex --override 'model_provider="openai"'`.
When a `kind = "codex"` provider configures a non-OpenAI `base_url` (not
`openai.com`, `*.openai.com`, or `*.openai.azure.com`), atr defaults
`-c web_search="disabled"` on headless runs; an explicit `web_search`
override wins both ways (see [CONFIG.md](CONFIG.md#provider-capabilities)).

`atr providers add ollama` / `atr providers add spark` write the custom
provider into `~/.config/opencode/opencode.json`.

**Local models.** OpenCode 2.x with Ollama is tested (OpenCode 2.0.28,
`ollama/qwen3-coder:30b`, 32k context). atr denies the model's shell and other
risky tools on every OpenCode run (`OPENCODE_CONFIG_CONTENT`, see
[USAGE.md](USAGE.md#providers-and-opencode)), runs verify, commits and opens PRs
itself, and applies the no-shell guards (scratch cleanup, main-checkout guard,
fresh session on retry; [CONFIG.md](CONFIG.md#guards-no-shell-providers-vs-every-provider)).
One run at a time per Ollama model. Usage for OpenCode, Cursor,
and Codex shows `not reported`.

## Token caching

Prompt-cache numbers come from the official CLIs only. `atr usage --plan` (and MCP `plan_usage`) additionally issues read-only GETs on an allow-list: Claude `https://api.anthropic.com/api/oauth/usage`, Cursor `https://cursor.com/api/usage-summary`, Codex `https://chatgpt.com/backend-api/wham/usage`. Cursor's user id is the WorkOS `user_…` id from the session JWT or from local Cursor auth-id fields when `cursorAuth/userId` is missing. On macOS an encrypted `state.vscdb` access token is read from the keychain item `cursor-access-token` (account `cursor-user`). A stored Claude `claude_stream` window is a fallback only while `resets_at` is still in the future; a passed reset is `unknown` (`stored claude_stream (stale)`). Grok Build reuses the existing local `grok agent stdio` method `_x.ai/billing` (not HTTP). Antigravity runs `agy usage --json` (20s, read-only, no agent turn, no login, no keychain) on that same five-minute refresh and shows Gemini and Claude/GPT 5h and weekly windows (`gemini_5h`, `gemini_7d`, `claude_gpt_5h`, `claude_gpt_7d`) in the dashboard, `atr usage --plan`, MCP `plan_usage`, Telegram/Slack summaries, and quota-aware routing. A missing, signed-out, or unparseable CLI stays `status: unknown` (logged once, never failing a task). OpenCode (including local spark and Ollama) has no proven GET meter and returns `status: unknown` with a reason. Tokens stay in the CLI's own files for the length of the request. Results are cached in memory for about five minutes. Set `ATR_PLAN_USAGE=off` to skip the reads.
The goal is high prompt-cache hit rates on first runs and resumes.

**What atr does**

| Lever | Behaviour |
|---|---|
| Worktree pool | Reuses `.atr/wt/<provider>-<n>` per repo+provider so cwd/git in the CLI system prompt stay byte-stable. Each slot has one persisted owner (task id). A second live task gets the next free slot, or waits if every slot is owned. Checkout is refused when another live task still owns the tree. Idle finished tasks do not keep a slot, except a `waiting` or `needs_attention` task whose tree still has undelivered work: uncommitted edits, or commits that no remote-tracking ref and no other local branch has (its own `<prefix>/<key>` branch does not count). That task keeps the slot (allocation, `worktree_blocked_by`, self-heal slot cleanup, and gc all agree) until the work is pushed or opened as a PR, the task is done/cancelled/failed, or the tree is clean; the next task takes another slot or waits instead of `reset --hard` over it. Slots are checked before a task is claimed: when every slot of its provider is owned, it stays `queued` with `waiting for a worktree slot: held by <task> (<reason>)` in `atr status`, `atr tasks`, the dashboard and `atr doctor`, and when finished tasks are the holders it runs on the next provider its class list or the global order allows (a model pin waits; slots owned by live tasks free themselves, so it waits for those too). `atr slots` lists owned slots, and `atr slots release <task>` frees a held one after saving its uncommitted and unpushed work under `refs/atr/leftover/<slot>-<unix-ts>`; the files stay in the tree and the task keeps it as its preferred directory (its next turn takes that slot back as it is when it is still free; another task that took it saves leftovers before its reset). Once the holder has rested longer than `[worktree] held_slot_release_after` (default `24h`), the once-a-minute gc tick of `atr serve` releases it through the same path (never a running or queued task or a task with a live run). A TUI or chat assistant session (Telegram or Slack) is not released by that age; it is released only when the opt-in `[worktree] held_slot_idle_release` is set and its last turn ended that long ago (default off: kept). Every automatic release sends one `held` notification, so a `[telegram] events` or `[slack] events` list without `held` does not get it; `atr status` lists each held slot with its age and when it is released. Untracked tool caches in `[cache] slot_ignore_untracked` (default `.boost`, `.boostgraph`) are not undelivered work and are left out of leftover snapshots. If a slot directory is gone but git still lists it (`missing but already registered`), atr runs `git worktree prune` in that repo and adds the slot again (once; `-f` only when the path is still absent). Self-heal slot cleanup skips queued/running/in-flight owners and any task whose status changed inside `[selfheal] slot_grace` (default `2m`); a leftover tree from a finished PASS is not treated as the new occupant's to fail. If a slot is still reclaimed under a `waiting` task that never got a session, that task is re-queued. Before a reset, uncommitted leftovers (tracked and untracked) are saved as a commit under `refs/atr/leftover/<slot>-<unix-ts>` in the repo (`git show <ref>`; the path is logged as a warning) and the slot is cleaned, so a cancelled run can never make the next task's `checkout -B` fail. Reset (`checkout -B`, `reset --hard`, `clean -fd`) only when a **different** task lands on a slot it owns. A proof-lane key that embeds a PR sha (`m1-347-3ea14be3-android-r3`) resets to that commit, clean index and worktree, instead of the base branch. A proof lane whose key has no sha (`app-repo-363-android`) asks GitHub about its issue or pull request before every start: an open pull request resets the tree to its head (fetched as `refs/pull/<n>/head` when the checkout does not have it yet), an open issue starts at the base branch, and a merged or closed one is not started. That task ends `cancelled` with the reason `Not started: pull request <owner/repo>#<n> is already merged.` (or `issue ... is already closed.`): no worktree, no run, no notify. When `gh` cannot answer, the lane starts at the base branch as before and the log says why. `protect_tests` diffs against the same commit so a head that is behind the base is not `tests_modified`. A test file that differs only because the run brought the base branch in (a fast-forward, merge or rebase onto the local or the remote base branch) is the base branch's change, not an agent edit, unless the lane's own start commit had changed that file too. The check does not stage anything in the worktree's index, and an index that an older atr left with stale blobs (`MM` in `git status` while `git diff HEAD` is empty) is refreshed when the task gets its tree back. On a same-session retry after a wall-clock cap, `protect_tests` snapshots test files before the retry run so pre-existing divergence is not flagged when only the retry did not touch them. Same-session stall retry, resume, session fork, follow-ups, and a restart resume reuse the tree as-is when that task still owns it (including detached HEAD and dirty files). A task's stored worktree path only names the directory: every reset notes the task it was for in the slot's `.atr/slot-task` (and marks the slot with `.atr/slot-reset` until it is done, so a reset that stopped half way is finished before anyone keeps the tree), and a task that comes back to a slot another task was given meanwhile gets it reset like a new task (on its own branch when that has commits, else at its start commit; the log says `worktree slot was reused since this task's last turn`). A proof lane's kept tree is also read before every run for which atr knows the commit under test (the pull request head GitHub gave, or the commit in the key; not when the key names none and `gh` cannot answer), whatever `refs/atr/proof-start/<key>` says: a tree whose HEAD holds the pull request head (or the commit in the key) stays as it is, and one that is behind a pull request that moved on, or on another history, is reset to that commit after its leftovers and own commits are saved under `refs/atr/leftover/...`, the note is written again, and the progress the lane noted for `[proof] carry_over` on the old commit is dropped (also when the tree already holds the new head and is kept). A lane whose old progress or old note cannot be cleared does not start. `[cache] worktree_pool = false` restores one folder per task key. |
| CLI system-prompt slot | Stable prefix (system prompt + `AGENTS.md` unless `native_agents_md` + provider contract) is written to `{worktree}/.atr/system.md` (OpenCode: a state-dir path, see next sentences). Claude gets `--append-system-prompt-file` (path). Codex gets `-c model_instructions_file` (path; replaces Codex's base prompt). OpenCode gets a first `--file` attach (2.x has no `--system`) from one fixed path per provider and prefix content under the state directory, because OpenCode puts the attach path into the message text. Grok Build's `--rules` is the rules text (`grok 1.0.89 --help`: `--rules <RULES>`, "Extra rules to append to the system prompt"; no rules-file flag), so atr reads that file and passes the bytes as one `--rules` argument, with no shell. Grok keeps those rules in the session: a resumed (`-r`) or forked turn gets them back without a new `--rules` (#625). A Grok provider with `plugin = true` starts new sessions over `grok agent stdio`, which has no `--rules`, so there the prefix stays at the top of the prompt. Cursor has no slot; the prefix stays in the prompt file. Antigravity (`agy`) has no slot either (#524): it has no system-prompt flag, its only way in is an `always_on` rules file inside the workspace (`.agents/rules/`, cut off past 24 KB and sharing a 20k-token budget with global rules), and its prompt cache does not reach across conversations (the same 22k-token prompt in a new conversation reads 0 cached tokens). So the agy prefix stays at the top of the prompt, before `----- atr variable -----`, and later steps and resumed turns of the conversation read it from cache. A `system_prompt_flag` on an agy provider is ignored. |
| Claude dynamic sections | Claude Code puts per-machine sections (cwd, environment, memory paths, git status) in its default system prompt, before atr's `--append-system-prompt-file` text, so each new branch or slot changed the prefix and first runs shared only the ~12k tool block (#626). When `claude --help` lists `--exclude-dynamic-system-prompt-sections`, atr adds it to every Claude command it builds: first runs, resumes, keepwarm pings and TUI turns. Claude then moves those sections into the first user message, and its base system prompt plus atr's prefix are the same bytes across tasks, slots and branches. The probe runs once per Claude binary (path and mtime, so an upgrade is probed again); an older CLI without the flag, or a probe that fails, gets the old command. Only an answer from a successful `--help` is cached for good; a timeout, spawn error or non-zero exit is remembered for 10 minutes and then probed again, so a broken CLI does not block every command on a fresh probe. A flag already in `[[provider]] args` or `extra_args` is not added twice. Keepwarm's warm rule (write below half of read, `MAX_WRITE_RATIO`) was re-checked: an expired 50k+ session still writes more than half of what it reads, since the shared part is the tool block plus atr's prefix. The first resume of an existing session after an upgrade misses its cache once, because its system prompt changes. |
| `AGENTS.md` once | CLIs that load `AGENTS.md` themselves (`native_agents_md`, default on for Codex, OpenCode and Cursor) do not get atr's copy in the prefix, so the file is not sent twice. |
| Role-independent prefix | Review prompts start with the fixed instructions and schema, then the task key and diff. A plan run builds its prefix before the plan args (grok `permission_mode = "plan"`) and puts the planner text after `----- atr variable -----`, so it shares the normal run's prefix hash. |
| Resume delta | Follow-ups send only the new messages (and optional handoff). The stable prefix is not re-sent. |
| Variable tail | Per-task text (task header, workspace note, `## Repo lessons (atr)` when `[lessons]` is on, handoff, messages) goes after `----- atr variable -----`, so it never changes the prefix hash. |
| Provider affinity | Retries and follow-ups stay on the same provider and session. Work still inside `cache_window` (Claude ~5m, others 60m) is scheduled first; remaining queued tasks for that provider are batched next. |
| Ollama | OpenCode `keepAlive` default `24h`. At most one inflight task per model. |
| Metrics | Headline hit% is only runs with ≥ 40k prompt tokens (`[cache] headline_min_input`). First-run and resume rates are shown separately. Short runs are listed but excluded from the headline. Same split in `atr usage`, `atr status`, and the dashboard. |
| OpenCode token counts | Each OpenCode `step_finish` is one model call and carries that step's own `tokens` and `cost`, not a running total (a real multi-step 2.x run reads input 7455, then 128 with the prompt as cache reads). atr adds the steps up for the run, in the stored usage row and in the kill-switch's live check (#670); every other kind except agy repeats running totals, so its last usage event is the run. The stored hit ratio is the whole run's, cold first step included. `tokens.reasoning` is not counted. |
| agy token counts | agy's `input_tokens` leave the cache reads out, so atr stores them as they are (Codex is the kind whose input includes the reads and is reduced). agy hit = `cache_read / (input + cache_read)`. In `stream-json` each finished `step_update` (one model call) carries its own `usage`, and atr adds those up for the run. The final `result.usage` is the running total of the whole conversation, so after a `--conversation` resume it also holds every earlier run; atr does not store it. A run with no finished step stores that total only when the conversation has one turn (`num_turns` 1, or no `num_turns` on a run that did not resume); otherwise it gets no usage row and is `unknown`, out of hit rates. Runs recorded by v0.1.60 through v0.1.92 show agy at 0 input and about 100% hit (#524). |
| Miss classification | Each finished run is classified as `hit`, `expected_cold`, `avoidable` (idle gap > cache lifetime or changed system prompt / `--mcp-config` / model / `extra_args`), or `unknown` (no cache numbers reported). Stored on `runs`, surfaced in `atr tasks <key>`, `atr usage` (with avoidable idle-gap buckets for keep-warm tuning), dashboard JSON/UI, `atr doctor` (24 h rate check), and opt-in `cache_miss` notifications. |

**What you control**

| Setting | Where |
|---|---|
| `[cache] worktree_pool` / `headline_min_input` | `config.toml` |
| `[[provider]] cache_window` | How long atr treats a session as warm (Claude default `5m`) |
| `[[provider]] system_prompt_flag` | Override the slot flag if your CLI build differs. For Grok, `--rules` and `--append-system-prompt` receive the file's text; any other value receives the path |
| `[[provider]] native_agents_md` | `true`: the CLI loads `AGENTS.md` itself, atr leaves it out of the prefix (kind default: Codex, OpenCode, Cursor) |
| `[[provider]] keep_alive` | OpenCode/Ollama `keepAlive` (default `24h`) |
| vLLM prefix caching | On the vLLM server: enable prefix caching and `--enable-prompt-tokens-details` so OpenCode/Codex can report cache reads |
| Ollama `keep_alive` | atr writes `keepAlive` into `~/.config/opencode/opencode.json`; you can also set it in Ollama itself |

`atr doctor --cache` checks that two rendered tasks share a byte-identical prefix and says where each provider's prefix goes (`prefix in: claude --append-system-prompt-file, codex model_instructions_file, agy prompt (agy has no system-prompt slot)`). A Grok provider shows `--rules`, or `prompt (plugin grok: ...)` when `plugin = true`.

See [DESIGN.md](DESIGN.md) §5 for the prefix contract and hit-rate math.

## Driver, planner, and review

`driver` is the provider used for **planning** and **review**. Empty means Grok
if that provider is enabled, otherwise the first enabled provider. `atr init`
asks which one to use; change it with `atr driver set <provider> [--model M]`.
A disabled driver or missing CLI is skipped for the next provider in order; a busy
one makes the task wait; run failures (signed out, limit) fail over like workers.
See [CONFIG.md](CONFIG.md#choosing-the-driver-provider-and-model).

Planning and review work with any provider. Grok-only extras (plugin,
`grok usage`, session fork) switch off when the driver is not Grok.

### Planner

The driver reads the issue and the repo **read-only** and returns:

```json
{"subtasks":[{"title":"…","prompt":"…","provider_hint":"grok","deps":[]}]}
```

Parent/child links are stored on the task and shown in `atr status`, the
dashboard, and Telegram `/task`. Default `planner.mode = "auto"` only splits
when the issue is long (`auto_chars`, default 4000). Set `mode = "off"` to
disable, or `always` to split every new issue.

Grok plan command (verified on 1.0.52): `--max-turns N --output-format json
--json-schema … --permission-mode plan`. Other providers use their
structured/JSON output, or a fenced JSON block.

The planning session ends with the plan. `--check-only` / `check_only` does
not apply to this turn: a successful plan is outcome `success` and still
spawns the worker, which inherits `check_only` so a no-diff worker run is
`checked` instead of a no-op. When the task becomes a worker (one
subtask, an empty plan, or output atr can't parse), the worker starts a fresh
session, with the original task and the planner's summary in its handoff block.
A resumed Grok session would still be in plan mode and refuse every edit. An
empty or unparsable plan runs the original message as one task. `atr retry` on a
task still in the planning role also starts fresh.

### Review

When `[review] enabled = true`, the driver reviews the worker diff after a
successful run (and passing verify). Verdict is `approve` or `request_changes`.
Requested changes go back to the original worker session. `max_rounds`
(default 2) caps the loop. Grok uses the bundled `/review` skill under `-p`
with at least 15 turns.

A proof lane is never reviewed: it has no change to review, and its last run
must stay the one with the `VERDICT:` line.

### Grok extras (1.0.52+)

| Extra | What |
|---|---|
| `--max-turns` | Set on every Grok run. Planner is read-only (`--permission-mode plan`). |
| `plugin = true` on the grok provider | Uses `grok agent --plugin-dir <atr-plugin> --always-approve stdio` (JSON-RPC). `-p` rejects `--plugin-dir`. The plugin lives under atr's data dir — **never `~/.grok`**. Hooks POST `PostToolUse`, `SubagentStart`/`Stop`, `Stop`, and `StopFailure` to `http://<listen>/hooks` for live dashboard/Telegram progress. Optional `[plugin] test_command` makes the Stop hook wait until that command passes. The atr skill is bundled. Custom `--agents` are not used. |
| Checkpoint retry | Failed verify/stall/review retries fork: `-r <sid> --fork-session -s <new uuid>` so the original session is kept. |
| `grok usage <sid>` | After each run, session `inputTokens` (includes cache reads), `cachedReadTokens`, `cacheCreationTokens`, `outputTokens`, `costUsdTicks` feed the dashboard. |
| Streaming events | `text`, `thought`, `tool_call`, `tool_call_update`, `usage`, `end`, `SubagentCompleted` are stored as the task timeline. |

`atr doctor` requires Grok **>= 1.0.52**. Detect uses the auth file or billing
stdio — not `grok auth status` (that command does not exist) and never
`grok login`.

## Transient retries

A run that failed on something that often clears on its own (provider
overloaded / at capacity, HTTP 429 without a parsed quota reset, 5xx,
HTTP 408 / request timeout, connection reset / timeout / dropped stream)
is not failed over or marked
`failed` on the first hit. `[retry]` (default on: 4 attempts, waits of 1, 2,
4, then 8 minutes) keeps the task `queued` with `retry_attempt` /
`retry_next_at` / `retry_reason` on the row so a `serve` restart still waits.
When the time comes, atr resumes the provider session with a short “continue
where you left off” prompt if the provider supports resume and a session id is
still stored; otherwise it reruns the last prompt on a new session.
`atr status` and Telegram `/status` show the wait. Notify fires once per
scheduled retry (`retry <key> in 2m (provider overloaded, resume)`),
unless `[telegram] events` is set and does not include `retry`.
`[notify.tincan]` uses its own `events` list (retry is off in the Tincan
default set).
When the wait is over the scheduler starts through `try_start_run` (same
cross-process `max_parallel` as serve and TUI).

A run that ends `limit` cools its provider until the reset the CLI stated
(a structured `resetsAt` / `retry_after`, or text such as `Resets in
1h27m34s`), else for `cooldown_after_limit`, and the task fails over. A CLI
that exits non-zero with only an `error: … quota reached` line on stderr (agy,
#361) counts as `limit`. While a stated reset holds, even a task whose session
is on that provider does not resume there: it moves on with a fresh session on
the next provider, or waits `queued` with `providers cooling: <name> until
<time>` when every provider it may use is cooling.

If another provider can take the task, existing failover still runs first.
Retry is for when this task would otherwise fail or sit on the same CLI
(and compare arms with a strict pin never retry). Auth, invalid CLI arguments,
quota with a reset already handled by `quota.rs`, and task-logic failures
(`needs_attention`, tests failed) skip this path.
Stall hangs still use `[[provider]].health.stall_resumes`. A stall retry
reuses the same worktree without checkout/reset. Heartbeat silence is not a
stall while the CLI process tree is still burning CPU/IO or the worktree is
being written (a detached test driver counts). When a proof lane's evidence
(`lanes.txt`) records a hard flow failure (`stopped on <flow>`), atr waits a
short stop grace (`60s`) and then terminates the CLI as `proof_hard_fail`
instead of waiting for `run_timeout`. The per-run wall-clock cap
(`[[provider]] run_timeout`, default `90m`) is a different event: outcome
`run_timeout`, Telegram `cap reached …`, skip reason `wall_clock_cap`. It
does not mark the provider degraded or cooling, and a pinned provider does
not overflow unless `overflow_on_cap` allows it. Per-task and
`[labels.<name>]` overrides apply (task > label > default). `atr retry`
clears the persisted schedule. A Telegram assistant task (`tg<chat>`) that
stalls or hits its run cap fails only that run (the chat is told it timed
out) and does **not** mark the provider degraded or retry/failover other
work.

## Telegram

The bot is private-chat only (`chat.type == private`; `from.id` must be
allowed). Outbound text goes through `redact_secrets`. `[telegram] events`
filters task notifies, and `[telegram] alerts = "failures"` keeps only
`failed`, `needs_attention`, `held`, and cap-exhausted alerts (`all` is the
default); command replies, health, token-expiry and the daily summary stay
unfiltered. There is no `/sh` and no Telegram path that execs
a shell.

Scheduler task alerts render as short plain-words cards (3–6 lines): state in
words, task title with issue/PR links, a `Why:` line (including changed test
files with `+A/-D` line counts for `tests_modified`), `<host> · <provider>/<model> · ran <dur> · try N/M`,
and a `Next:` line with the exact command (`/approve <key>`, `/retry <key>`,
`/task <key>`, `/diff <key>`, `/cancel <key>`). Repeated alerts for the same
task and state are suppressed for 6 hours (or until the task transitions to a
new state), and batched messages group cards from the same task chain together
while dropping exact duplicates. `/approve <key>` is Confirm-gated on a
`needs_attention` task: it keeps the agent's test edits (`protect_tests_skip`),
queues a short note, and re-runs the task.

On a hub with remote `[[worker]]` entries, `/status` appends an **Other hosts**
section by polling each enabled remote worker's `/status` in parallel (3s
timeout), showing running, waiting, held, and needs-you tasks with their reason
and PR/issue link (or `unreachable`). Setting `[telegram] daily_summary = "04:00 UTC"`
sends a morning digest with **Needs you**, **Sent back** (needs_attention tasks a
`[[repo]] owner` has), **Still open**, and **Done** task lists (with links) plus
provider usage.

`/add [repo|host] [--provider P] [--model M] [--agent A] [--labels a,b] <prompt>` parses
flags, then posts Confirm (workspace, provider, model, agent, prompt
preview; `labels:` and the class list only when `--labels` is present).
Two class labels are refused before Confirm. Queueing happens only in `handle_add` after Confirm from the
same allowed chat. `host` is workspace kind `dir` at `telegram.host_dir`
(default `~/atr-ops`, created if missing; `mini_dir` is a deprecated
alias) — not a git worktree, and not the assistant throwaway repo under
`worktree_root/_src/assistant`. Host tasks are keyed `host-<slug>`.
`mhost` is only a repo name when an enabled `[[repo]]` is called `mhost`.
A leading em/en dash on a flag token is normalized to `--`.
`--provider` plus `--model` is the v0.1.41 strict pin (`submit_with_model`,
`provider_hint` + `model_override`). `--provider` alone is a soft hint.
`--agent` is stored in db meta (`task.agent.{key}`) and added as
`--agent` on grok/claude only.

`@provider …` is one assistant Q&A turn on that provider (no Confirm).
`/assistant <provider>` writes `telegram.assistant.{chat}` in the state
db; `/assistant` shows it. When the hint is set, `pick_provider` skips
`telegram.assistant.providers` so the mention or chat pin wins. Config
`telegram.assistant.provider` and `providers` stay empty by default: then
the chat uses every `[[provider]]` with Grok Build (`kind = "grok"`) first and
the rest in file order, skipping a provider that is busy, cooling or limited
(`Config::assistant_order`, #400).

Assistant turn rules (#400, `src/telegram/turn.rs`):

- **No empty success.** A chat run whose CLI exits 0 without answer text
  (no grok `text` delta after its last tool step, no `result` text) ends
  `empty_reply`, never `success`. The session that answered nothing is
  dropped. A resumed session is retried once on a fresh session of the same
  provider; a fresh one fails over to the next provider; with none left the
  task is `failed` and the chat gets `assistant gave an empty answer. Try
  again, or /new for a fresh chat.` The reply text is never the run's outcome
  word (it once was a bare `success`).
- **Stale sessions start fresh.** Before a chat turn resumes its stored CLI
  session, atr checks the time since that session's last run (or warm ping)
  against `[telegram.assistant] session_max_idle` (default `1h`) and the
  session's last stable prefix hash against the current one. Either one
  stale: the session is dropped (log `assistant session is stale; starting a
  fresh one with a short chat summary`, with the reason) and the fresh
  session gets `## Earlier in this chat`: the last few answered turns, one
  line each. A provider switch gets the same summary instead of a worktree
  brief. The summary is built from the state db; it calls no model.
- **Snapshot without waiting** (#540). Every turn ends with a read-only
  snapshot (`atr status`, `atr doctor`, config). The doctor part is the last
  report (from the background run, or self-heal's check), used as is for 5
  minutes; an older one is used with its age while a new run goes on in the
  background, and with none yet the turn waits at most 2 s. A resumed turn
  whose doctor report and config did not change gets one line for them, not
  the whole text again. Before, every turn ran the full doctor (GitHub, a
  label list per repo, Tincan, the workers) before its CLI started: 28 s on
  a busy worker. Chat turns (assistant and TUI) also skip the host `settle`
  gap and do not start one for others, and a due grok billing probe runs
  beside the turn instead of before it.
- **Turn timing log** (#540). One worker line per turn before the CLI
  starts, `assistant turn: prompt ready, starting the CLI` with
  `stages=setup=… knowledge=… session=… summary=… prompt=… snapshot=…
  launch=… total=…` (milliseconds), `fresh_session` and `doctor`
  (`cached`, `stale`, `fresh` or `pending`); then `first output from the
  CLI` (ms after the spawn), `assistant turn: CLI ended` (`cli_ms`), `chat
  reply left to the hub's chat bot` and `hub report: chat reply handed to
  the hub` (`ms`). The hub logs `telegram: update received for a worker`
  (`age_s` from the message's date), `hub: assistant turn handed to the
  worker` (`placement_ms`, `send_ms`), `hub: worker chat reply stored;
  sending it now` and `hub: worker chat reply sent to chat` (`send_ms`).
- **Knowledge and diagnosis** (`src/telegram/knowledge.rs`,
  `src/telegram/diag.rs`). Before each turn the docs and skills built into
  the binary are written under `knowledge/` in the chat's worktree (only
  files that differ). After a successful turn, its `ATR: /diag …` lines are
  parsed against an allow-list, run as `atr --config <config> …` with a 60 s
  limit (stdin closed, output bounded and redacted) and queued to the same
  chat as one message with source `diag`, fenced as data. A run that
  consumed only `diag` messages is a diagnosis round; after 2 in a row atr
  runs no more and tells the chat. With the agent on, `SOUL.md` in the
  memory dir is the persona (stable prefix) and `<topic>.md` notes join the
  memory block. With `[telegram.agent.shared_brain] source` set
  (`src/tgagent/brain.rs`), the notify tick pulls the brain every
  `interval` and a fresh chat session pulls it too, on a background thread
  (one at a time, at most once a minute for session starts); the turn reads
  whatever copy is there as `## Shared brain` (in the stable prefix). `/brain note` is the only
  write: after Confirm, one commit pushed to `branch`.
- **Slack threads and one identity** (#400). `app_mention` events from
  allow-listed users in a channel listed in `[slack] mention_channels`
  (default empty: none) become `sl_<channel>_t<ts>` sessions; the thread rides
  along in the Slack transport, so replies, Confirm cards, the `/add`
  `output_spec` (`<channel>/<ts>`) and the end-of-task reply all go into the
  thread. Each chat message records who wrote (`telegram:<chat>` or
  `slack:<user>`, state db meta `assistant.speaker.<key>`); the turn's
  variable tail names that person from `[[telegram.agent.owner]]`. When a
  chat-started task ends `failed` or `needs_attention`, `[telegram]
  report_back` (default off) sends
  the alert card to the starting Slack DM or thread (Slack alerts go to the
  alerts channel) and to the starting Telegram chat when the `[telegram]
  events` / `alerts` filters kept the normal alert away from it.
- **Watch** (`src/telegram/watch.rs`, `[telegram.watch]`): the scheduler's
  `notify_run` hands `failed`, `needs_attention` and limit `fallback` events to
  `watch::on_event`; the notify tick (`watch::on_tick`) finds stuck tasks,
  releases incidents held for quiet hours, and checks open pull requests for
  ready-to-merge (`gh pr view --json state,headRefOid,statusCheckRollup`).
  Each incident is rate-limited per task (one hour), may run one allow-listed
  automatic action, and otherwise queues one assistant turn with source
  `watch` in the watch chat; the reply gets the incident's buttons. A handled
  event skips atr's own chat alert.
- **Suggestions** (`src/telegram/suggestions.rs`, `[telegram.suggestions]`,
  #402): `suggestions::on_tick` runs from `notify_batch::flush_due`. Off,
  it returns at once. On, it keeps the next time in `meta`
  (`suggestions.next_at`), checks the day's budget
  (`suggestions.turns.<day>`) and `watch::can_ask`, and queues one chat
  message with source `suggestions` in the target chat (`submit_with`, the
  watch way). `assistant_reply_inner` clears every command of a run whose
  messages are all such passes, and `run_diag_followup` skips its `/diag`
  lines (`run_only_suggestions`); a run that also holds the owner's
  message keeps the normal path. The budget (`claim_turn`) and the next
  time are claimed with `Db::meta_update` (`BEGIN IMMEDIATE`).
- **Local skills** (`src/assistant_skills.rs`, `[telegram.skills]`, #402):
  `scheduler::execute` calls `assistant_skills::sync` right after the
  knowledge pack for a chat turn. It reads the folder (`read_dir`: `*.md`
  and `<name>/SKILL.md`, no links, 50 skills, 20 KB each, redacted) and
  writes `knowledge/local-skills/<name>.md`, pruning the rest, through
  `util::refuse_symlinks_below`. Off, it only removes an old copy.
  `extend_assistant_prefix` appends `assistant_skills::prompt_lines`
  (empty while off).
- **Automations** (`src/automations.rs`, `src/db/automations.rs`,
  `src/telegram/automations_cmds.rs`, `[telegram.automations]`, #402):
  reminders in the `automations` table of the process that runs the bot
  (made on the first write, not a schema step). `automations::on_tick`
  runs from `notify_batch::flush_due`, the bot's notify tick: off it
  returns before any read; on it takes the due rows (`next_at` passed),
  marks each fired (`Db::automation_fired`, only an active row) and then
  sends `⏰ Reminder #n: …` with `telegram::send_automation`. It runs under
  `catch_unwind`; an error goes to the log and `meta`
  (`automations.last_error`) for doctor. `parse_when` reads the time in
  the display zone (`DisplayTz::instant`). Waits: `/when task` rows
  (`kind = when_task`, `spec` = the key) are ended by
  `automations::on_task_event`, called from `scheduler::notify_run` after
  the items hook (off: returns at once; on: `catch_unwind`, sends through
  `send_automation_async` on its own thread). `/when pr` rows (`when_pr`,
  `spec` = the URL, `next_at` = the next check) are checked by the tick
  (`check_prs`: `gh pr view --json state,headRefOid,statusCheckRollup`,
  `pr_outcome_from_json`), at most 3 a tick, and rescheduled by
  `pr_check_interval` until green, failed, merged, closed or 14 days old.
  Repeating ones (`every`, `spec` = `Schedule::spec`) are sent by
  `fire_every`, which stores the next time from `Schedule::next_after(now)`
  in the same `automation_fired` update, so downtime gives one message.
- **Items** (`src/items.rs`, `src/db/items.rs`, `[telegram.items]`, #402):
  the store for the assistant's items in the state db of the process that
  runs the chat bot. The tables (`items`, `item_links`, `item_comments`) are
  made by the first write with `CREATE TABLE IF NOT EXISTS` and are not a
  schema step (`user_version` is unchanged); a read before then answers
  empty and makes nothing; the three tables are made in one transaction.
  Nothing calls the store while items are off. The commands are
  `src/telegram/items_cmds.rs` (`Group::Items` in the command table, shown
  only while on); a quick-reply button carries `iy:<item>:<index>:<check>`,
  where the check is a hash of the question and its options, so a button
  from an older question changes nothing; an answer is one transaction
  (`Db::item_answer`). Task events reach items through
  `items::on_task_event`, called first in `scheduler::notify_run`: off it
  returns at once; on it runs under `catch_unwind`, logs an error and keeps
  it in `meta` (`items.last_error`) for doctor, and sends the owner's
  question on its own thread (`items_cmds::ask_owner`). `handle_add` makes
  the item of a chat-started task, linked, before the task is queued (and
  cancels it when the task is not queued); the assistant's
  stable prefix gets `items::PROMPT_INSTRUCTIONS` and each chat turn
  `items::prompt_block` after `VARIABLE_MARKER`, both only while on. The
  block holds only the items whose origin is the turn's own chat or thread
  (`telegram::item_origin_of_session`), never another chat's. The
  dashboards add `items` (`items::dashboard_view`, reads only) to
  `hub.json` (`hub::dash::snapshot`) and `dashboard.json`
  (`dashboard::snapshot_period`) only while on; both pages draw the Items
  box from it (the hub page's pure helpers sit between `BEGIN items
  helpers` / `END items helpers` and are tested under node).
- **Requeued turns.** A turn that fails over, retries, or waits for a
  provider (limit, empty answer, unavailable) is queued again: the chat gets
  one line such as `grok hit a usage limit; trying again…`, the "thinking"
  message stays, and the next run delivers the answer. The reply footer names
  the provider that answered.

Telegram-originated runs (and the host dir) get `[telegram.deny]` when
the CLI command is built: grok `--deny`, claude
`--disallowedTools Bash(<rule>:*)`, codex `-s workspace-write`.
cursor-agent and spark/opencode have no matching flag. Optional
`telegram.deny.wrapper` PATH-prepends git/rm/launchctl/sudo shims
(`deny-bin/` next to the state db, or the hardened worktree `.atr/bin`).
These are best-effort. GitHub branch protection is the hard backstop.

`[telegram.agent]` (default off) is a separate module. With the table
absent, the paths above are unchanged. When `enabled = true`, the
assistant's stable instructions carry the name and persona, then the stable
context (memory facts, topic notes, context files, shared brain), so the
provider caches them with the session (#400 prompt caching). Who wrote, the
recent turn log and the live hub/swarm block are appended after the variable
marker on each turn
(no extra HTTP: worker rows come from the hub's last `/status` poll, and a
cache older than 5 minutes is labelled stale). Typed `/memory`, `/remember`,
`/forget`, `/hub`, `/swarm`, `/whoami`, and `/label` exist only then.
`/forget` and `/label` need Confirm. `/remember` does not. Queued task keys
live in `queued.json` in the memory dir; a terminal status appends one log
line. Nothing is added to the database schema.

### Assistant roster

Optional (#673, off by default; settings in
[CONFIG.md](CONFIG.md#assistant-roster)). `[[telegram.bot]]` entries make a
short roster of named assistants (for example `alpha` and `beta`) in one atr
process. Each incoming Telegram chat or Slack thread resolves to at most one
bot: by Telegram chat id, or by Slack channel, where a `channel/thread_ts`
entry wins for its thread. A chat that matches no bot is answered by the
single assistant, exactly as without a roster.

The chat session stays one task per chat (`tg<chat>`, `sl_<channel>…`); its
row records the bot (`tasks.bot`). When a turn runs, the scheduler lays the
bot's settings over the assistant ones: its name, persona, memory folder,
workspace (`<worktree_root>/_src/assistant-bots/assistant-<name>`) and provider (its own
first, then `[telegram.assistant] providers`). Skills stay one shared folder.
A chat that moves to another bot in the config starts a fresh session rather
than resuming the other bot's: before each turn the row is moved to the bot
the config names now, unless a run of the old bot is still open (then the
next turn moves it). Each assistant run records the bot it ran as
(`runs.bot`), and its turn log and the memory commands in its reply stay with
that bot.

A bot with its own Telegram token gets its own long poll (one per token per
host, like the shared bot); its chats are answered and messaged only through
that token, and the shared poller skips their updates. Bots on the shared
token are told apart by chat id. Tasks a bot starts go through the normal
create path (`/add`, `/code`, `/test`); there is no second queue.

Each item records its owner in `items.bot` (`''` = the default assistant). The
commands take the bot of the chat they came from (`items_cmds::bot_here`); the
`ATR:` lines of a reply take the bot the run ran as (`runs.bot`). Every read
for a chat is filtered by it (`Db::items_list_of`, `item_counts_of`,
`items_open_from`, `Scope::get`), also the open items in a turn's prompt. A
task finds its item by its link, so its events need no bot; the question to
the owner goes to the item's origin while that chat still belongs to the
item's bot, else to a chat of that bot on a front end this process or its
hub sends on (`items_cmds::notice_target`). A question left to the hub
carries the item's bot (`ChatAlert::bot`), and the hub drops it if that chat
belongs to another bot in its own config. The
owner of an item is given by who creates it (`Db::item_create_for`), not read
from its origin, so an item can be made for another bot. A read of an items
table from before the column treats its rows as the default assistant's and
does not alter it.

Automations (part 3) record their owner the same way, in `automations.bot`.
`/remind`, `/every` and `/when` take the bot of the chat (typed) or the bot
the run ran as (`ATR:` lines), and `/automations` / `/automation` read only
that bot's (`Db::automations_list_of`, `automations_list_from`). The notify
tick and the task-event hook read due rows only of the bots in the config
(`automations::sending_bots`), so one of a removed bot waits, unsent, without
holding up the others. A `/when task` wait whose end event came while its
bot was gone is kept by the event hook: it sets the row's `next_at` (a task
wait has none otherwise) and stores the text it would have sent in `meta`
(`automations::missed_key`). Once the bot is back the tick sends that text,
once (`automations::catch_up_task_waits`); only the first missed end is
kept. Just before a due row is marked fired the live config is read again,
so a bot removed during a tick keeps its row. A task's status alone is never
read as an end, so a task parked in `waiting` (a plan parent, an empty
inbox) does not set a wait off. Each is sent by
`telegram::send_automation`, routed with the config as it is at that send:
to its origin while that chat still belongs to its bot, else to a chat of
that bot (`items_cmds::notice_target_of`), with the config as the bot sees
it (`Config::for_bot`), so an own-token bot's chat hears it through that
token.
A worker whose chat comes through the hub leaves it to the hub with the bot
(`hub_report::leave_bot_notice_to_hub`), and the hub drops it if the chat has
moved. A fired automation is plain text: no turn, no budget, no escalation
class, no item. With no roster every row is the default assistant's and the
path is the one from before.

Messages between bots (part 4, only with two or more;
[CONFIG.md](CONFIG.md#messages-between-bots)): the `ATR: /ask`, `/handoff` and
`/reply` lines of a roster bot's answer go to `telegram::bot_mail_cmds`. It
stores the message, its thread and a handoff's item in one transaction
(`Db::bot_message_send`; tables `bot_messages` and `bot_threads`, made on the
first message), shows it in the recipient's chat through that bot's token
(`telegram::send_as_bot`) and queues a turn there with message source `bot`.
That turn is an ordinary chat turn, so persona, memory, items, provider and
budget are the recipient's. While its chat is busy or its budget is used the
row stays `queued`, and the notify tick (`bot_mail_cmds::on_tick`) delivers
it: one message per turn, claimed (`sending`) before the turn is queued, so
never twice. One lock holds from the free and budget check until the turn is
queued, so two senders never both find a bot free. If the process dies in between, a later tick looks whether the
turn's chat message was stored and settles the row (`Db::bot_messages_recover`).
The turn's first line names the message (`## Bot message #3`). From it the
reply path knows which message a run handled (`handled_by`, also through the
`/diag` rounds of that turn), and anything the run sends is stored as a
follow-up in that thread, one hop further. `max_hops` and `max_messages` are
checked in the same transaction; the message that reaches one is the thread's
last, and each bot of the thread is told in its own chat. `Db::bot_threads` and
`Db::bot_thread_messages` read the threads for a list.

Escalation rules (#676, [CONFIG.md](CONFIG.md#escalation-rules)): a bot's
`escalation` table maps an action class (`start_task`, `open_pr`, `push`,
`cancel`, `settings`) to `allow`, `approve` or `deny`. When the bot's reply
proposes an `ATR:` command, `telegram::escalation` classes it before it runs:
`deny` answers with the reason and runs nothing, `approve` heads the usual
Confirm card with the rule, and `allow` settles that card at once through the
same apply code a Confirm tap uses (only where an owner's tap would be taken
from that chat). A classed command that applies at once when run (`/steer`,
`/config pull`, `/assistant <provider>`) is first held on a card of its own
(`Action::Proposed`), which runs it as proposed when settled. A class with no
rule goes the usual way.

Per-bot daily budgets (#675, optional; settings in
[CONFIG.md](CONFIG.md#per-bot-daily-budgets)) are checked where a bot takes
new work: before a chat turn is queued (a typed message, a watch incident, a
suggestions pass, a `/diag` follow-up) and before `/add` creates a task.
Usage is summed on demand from the state db since midnight in the display
time zone: the runs that ran as the bot (`runs.bot`) count as turns, their
input + output tokens plus those of every run of the tasks started from its
chats (`tasks.bot`) as tokens, and those tasks as tasks started. At 80% of a
limit the owner gets one alert per bot, limit and day (a `meta` marker per
bot and limit holds the day it was sent); at 100% one more, and the bot
answers its chat with the refusal instead of queuing. The alerts are also
checked after every run of a bot's chat or task ends. A bot with no limit is
never read, so a setup without budgets does exactly what it did before.
`dashboard.json` `roster_budgets` shows each bot's usage against its budget.

The roster page (part 5, [CONFIG.md](CONFIG.md#roster-page)) is server-rendered
HTML (`src/roster_page.rs`) with no form and no JSON route: without JavaScript
it renders in full with a Refresh link, and a small inline script fetches
`/roster?fragment=1` every 30 seconds to update in place while the tab is
visible (pausing on `visibilitychange`, with no full page reload).
`GET /roster` reads each bot's rows from the state db (`Db::bot_task_rows`,
`items_list_of`, `automations_list_of`, and the
`roster_budgets` numbers) and the thread list; `GET /roster/thread/<n>` reads
one thread. `dashboard::roster` answers for the same requests as
`dashboard.json`. A list that cannot be read says so instead of showing as
empty. The link on the hub and machine pages is put in when the page is served
(`roster_page::with_link`), so with no roster those pages are the built-in
files byte for byte.

## Tincan notifications

`[notify.tincan]` is a second sink beside Telegram. It reuses the same
`Event` kinds and filter names. Empty `events` is a **default subset**
(finished, failed, needs_attention, stalled, cap_reached, review, held,
cancelled), not Telegram's empty-means-all. A listed `stalled` still admits
`cap_reached`. Delivery is `tincan ask <agent> "<msg>" --notify --json`
(optional `--about`, optional `--urgent` on failed / needs_attention /
cap_reached). atr never waits on Tincan and never fails a run if the CLI is
missing or slow. A timeout kills the `tincan` process group and reaps it
off the scheduler. Assistant (`tg…`) and TUI (`cli-…`) keys are skipped, same
as Telegram task notifies. One event is one Tincan ping: Telegram reply
delivery does not send a second `finished`. Shadow tasks are skipped. The
message `status=` field is the task row after the transition; `pr=` is filled
when atr opened a pull request (`finished` waits until output delivery).

## Task dependencies (`after`)

`atr add … --after build,test` (same field on inbox / HTTP / MCP) stores those
keys in `tasks.deps`. The scheduler will not start the task until every
dependency is `done` or `waiting`. A missing, failed, cancelled, or already
`held` dependency puts the dependent in `held` (human needed). Status and the
dashboard show the reason; notify fires once. Cycles and unknown keys are
rejected at create time. `atr retry <key>` on a held task clears the hold and
the `after` list so it can run anyway.
Retrying the failed dependency releases its held dependents (and chained
holds) back to `queued`; they run once it succeeds and are re-held if it fails again.
If the dependency recovers some other way, the `[selfcheck]` sweep releases
the held task after `held_after` (default 10m).

## Self-check sweep

Every `[selfcheck] interval` (default 10m) serve sweeps for stuck work: a live
run with no output (stall), a provider in cooldown or degraded, a task held
after its dependency recovered, a hub worker whose `/status` is unreachable, a
hub lane that no worker picked up, a finished task's dirty pool slot, and the
HTTP listener. It fixes what is safe (resume the stall once, release the hold,
request a lane reassign once, save and clean the slot) and sends one
de-duplicated Telegram alert plus, in hub mode, one Tincan wake to the repo's
`notify_agent` for the rest. Each worker sweeps its own tasks; the hub also
checks its workers and lanes. The last sweep is kept in the state DB and shown
by `atr doctor --live`. Details: [CONFIG.md](CONFIG.md#self-check-selfcheck).

## Host CPU / memory gate

`[host]` (default on: 1-minute load / cores > 0.85, or available RAM < 512 MiB)
keeps new work queued while the Mac Mini (or Linux host) is busy. Status
prints `host: load … — waiting: …`. While the gate is on, starts are one at
a time with `settle` (default 30s) between them. Sampling uses `sysinfo` and
fails open. Separate from per-provider `max_parallel`. `enabled = false` or
thresholds of `0` turn the checks off.

The line shows memory once, as available memory (macOS free + inactive +
purgeable, Linux `MemAvailable`) of the installed RAM, `24.0 of 48 GB
available (50%)`, and the macOS pressure tier as its own signal; the gates and
the hub use that same figure.

On top of the start gate (#185): `max_heavy` caps atr coding runs, proof
lanes that boot a simulator or emulator, plus
external heavy jobs that outside tools announce with pid marker files in
`external_jobs_dir`; on a busy host agent CLIs and verify commands get
`CARGO_BUILD_JOBS` / `RUST_TEST_THREADS` caps; verify waits up to
`verify_wait` for headroom; and `nice` can lower the priority of those
children. `[host] adaptive` (opt-in) lets testing + coding go above
`max_total` up to `max_total_adaptive` while load per core and available
memory are under their thresholds and memory pressure is not warn/critical,
and backs off to `max_total` otherwise; the host line says which and why
(`total 1/6 (adaptive: load 0.15/core, 24.0 GB available)`).
`dashboard.json` and `/status` are built on the blocking thread pool,
so `/`, `/health`, and `/status` stay responsive while the host is saturated.
In hub mode the hub projects each worker's load and memory after the task's
estimated cost and assigns to the worker with the most headroom, or waits with
`no worker under limits (…)`. See [CONFIG.md](CONFIG.md#heavy-runs-external-jobs-and-build-parallelism)
and [HUB.md](HUB.md#compute-aware-placement).

## Run context in logs and run metrics

Each task run logs inside a `run` span, so every line it writes ends with
`task=<key> provider=<name> lane=<lane>` (`lane` is `code`, `plan`, `proof`,
`review`, `assistant` or `tui`; lines written before the task is read have no
`lane`). The run's own lines do not repeat `task=` or `provider=`, and the
work a run hands to another task or a blocking thread (CLI stdin and stderr
readers, git and disk steps) logs inside the same span. A second CLI turn
inside a run (built-in review on the driver provider) logs in a `cli` span
that adds its own `provider`, last on the line; a CLI turn outside a run (a
lessons reflect turn) has `task` and `provider` in that span. Both spans are
ERROR level, so a level filter such as `RUST_LOG=warn` keeps them on and a
warning still names its task and provider. The spans write no lines of
their own and a line shows its event's level, so an ERROR-only view
(`RUST_LOG=error`) shows the same lines as before. A filter that names only some
modules (`RUST_LOG=atr::runner=debug`) also turns off the spans of the
others, as for any tracing span. `/status` has a `run_metrics` object with the counters of this
`atr serve` process since it started (`since`), kept in memory only:

- `runs`: `started`, `finished`, `failed` and `in_progress`. `finished` is a
  run that returned without an error, whatever the outcome of the task: also
  one that had nothing to do, or whose CLI was interrupted or cancelled.
  `failed` is a run that returned an error or was aborted. A run ended by a
  stop of `atr serve` can count as either.
- `lanes`: runs by lane.
- `outcomes`: final outcomes, by count. Only runs that reached the post-run
  checks have one, so these can add up to less than `finished`.
- `phases`: a list in run order (`prepare`, `preflight`, `worktree`,
  `workspace`, `session`, `prompt`, `cli`, `usage`, `checks`, `outcome`,
  `finalize`) with `count`, `total_ms`, `avg_ms`, `max_ms` and `last_ms` for
  each phase a run went through.

`atr status` is its own process, so it reads `run_metrics` from the running
`atr serve` (`GET /status` on `listen`, hub or not) and prints them as
`runs since …`, `run lanes:`, `run outcomes:` and `run phases (avg / max):`
lines, or `runs: unknown (…)` when nothing answers. The dashboard shows them
in its "Runs since start" card, and the hub dashboard shows each worker's in the
Details of its machine card (from the `/status` the hub already reads).

## Shared config (hub-owned class lists and repo list)

Off unless `[shared_config]` is set. The hub (`serve = true`) answers
`GET /shared-config` with its `[labels.<name>]` class lists (`providers`,
`strict`, `priority`), its hub-routed `[[repo]]` list (`name`, `github`,
`notify_agent`, the repo's `[hub.allowed_workers]` list) and each `[[worker]]` name and label, plus a version that is a
hash of those lists. A worker (`hub_url`) pulls it on start and every
`poll_interval`, saves it beside its state db, and lays it over its own config
at every load: the hub's lists win for those fields, and slots, platforms,
paths, `[[provider]]` blocks and tokens stay as the local file says. A new
version reloads the worker's config without a restart. The worker reports the
version it applied in `/status` (`shared_config`); the hub compares it with its
own and flags a worker that differs in `atr worker list`, `atr status`, the
dashboard and `/config shared`. Operating it:
[hub-and-workers.md](hub-and-workers.md#shared-config).

## Task wall clock

`task_timeout` (default `4h`) caps one attempt of a task, measured from the
first run since the clock was last restarted (`tasks.clock_started`). The
clock restarts on `atr retry` (Telegram `/retry`, `POST /tasks/<key>/retry`)
and when a new message arrives for a finished task (`waiting` (shown as
`idle`), `done`, `failed`, `needs_attention`, `cancelled`, `held`), so a long-lived Telegram chat or an
old issue does not time out because it started days ago. Retry also unconsumes
the last finished run's messages when none are pending — the scheduler only
starts a task that has an unconsumed prompt. Internal requeues
within an attempt (verify retries, review rounds, stall resumes, failover)
keep counting.
This is the **task** clock (`task_timeout`, default `4h`), not the per-run
CLI cap (`run_timeout`, default `90m`). A long Maestro proof that is still
making progress can hit `run_timeout` while well under `task_timeout` and
well under the provider's usage limit — that is `cap_reached`, not a stall.
When a queued task is past `task_timeout`, atr marks the task `failed`, sends
`failed <key> (task timeout)`, and records a finished run with outcome
`task_timeout` plus a `task_timeout` event (limit, run count, provider), and
captures the result text and diff. `atr tasks <key>` shows it even after the
log has rotated. With `[lessons]` on it also queues a reflection (signal
`task_timeout`), like other informative failures.

## Per-task kill-switch

Optional hard limits per task (#665): `max_tokens`, `max_cost_usd`,
`max_turns_total` and `max_repeated_failures`, task > `[labels.<name>]` >
`[[provider]]`, all off when unset. Spend is summed over every run of the
task in the `task_timeout` window, across resumes and provider failovers.
While a CLI streams usage, the runner adds it to what the task spent before
and stops the process group (like the run cap) when a limit is reached and
the CLI does not end by itself within a short grace: outcome
`budget_exceeded`. A limit crossed by the run's own final result does not
kill it; the result is settled and the next start is refused. Before every start (first run, resume, retry,
failover) the stored totals and the newest run outcomes are checked again,
so usage reported only at the end of a run refuses the next start. The loop
cutoff stops a task whose newest runs end with the same failure signature
`max_repeated_failures` times, or whose resume of the same session made no
change to the work tree and failed the same way: outcome `loop_detected`.
Either stop ends the task `failed` with no resume, retry or overflow, and
the result, PR or task comment and `failed` notification name the limit,
the value reached and the provider. See
[CONFIG.md](CONFIG.md#per-task-kill-switch).

## Compare (parent and arms)

A compare task runs one job on two providers and keeps the better result.
It is a parent `K` (role `compare`, status `waiting`, shown as `idle`; the scheduler never
runs it) plus two arms `K-a` and `K-b` (role `arm`, `parent_key = K`, the
same message, `output_kind = text` so an arm never delivers anything).
The parent and both arms carry the task's `labels` and kill-switch limits,
so `[labels.<name>]` settings (kill-switch limits included) apply to each
arm, resolved task > label > provider key by key.

Each arm has a **strict provider pin** (`tasks.pin_strict`):

| Situation | Normal task | Compare arm |
|-----------|-------------|-------------|
| Pinned provider busy, cooling, degraded, or over quota | tries the next provider | waits in `queued` |
| Pinned provider disabled, unknown, CLI missing, or lacking a needed capability | tries the next provider | `failed` before any run (a marker run with outcome `arm_unavailable`) |
| Limit, auth, unavailable, server error, spawn error, `needs_attention`, stall past `stall_resumes` | fails over through `handle_failover` | `failed`, with an `arm_unavailable` event on the run |
| Stall within `stall_resumes` | retries the same session | same (on its own provider) |
| Run wall-clock cap within `stall_resumes` | retries the same session (`cap_reached`) | same (on its own provider) |
| Run wall-clock cap past `stall_resumes` | `needs_attention` if the task pinned a provider (unless `overflow_on_cap`); else failover with reason `wall_clock_cap`, not `limit` | `failed` (strict pin) |

So both arms can never collapse onto one provider. Arms skip the review
loop.

**Workspaces.** Each arm gets its own worktree (`<worktree_root>/<repo>/K-a`,
branch `atr/K-a`), never a pool slot. It is hardened like a shadow run (a
`pre-push` hook, `pushurl = no_push`, the read-only `gh` wrapper, no GitHub
tokens in the environment), but the git settings go into that worktree's own
`config.worktree` (atr turns on `extensions.worktreeConfig` in the repo), so
the repo's shared config and other tasks can still push. Each arm run also
records a `shadow_results` row.

**Judge.** When both arms are terminal (`waiting`, `done`, `failed`,
`needs_attention`), one caller claims the parent (atomic update of
`compare_decision`) and judges:

1. Candidates: arms whose last run succeeded and whose verify checks all
   passed. A success with no verify checks is not a pass.
2. If any candidate has a non-empty diff, empty-diff candidates are dropped.
3. Lowest diff (added + removed lines from `git diff --numstat` against the
   merge-base with the repo's `base`, plus untracked files, excluding
   `.atr/`), then fewer files, fewer `verify_failed` runs, fewer tokens,
   lower cost (when both report one), shorter total run time, first arm.
4. The decision (winner, reason, walkover, per-arm numbers) is stored as JSON
   in `tasks.compare_decision`; `atr compare show K` prints it.

**Winner.** atr removes the hardening from the winner's worktree, renames its
branch `atr/K-x` → `atr/K`, and the parent `K` takes over the worktree,
provider and session (role becomes `worker`, so follow-ups resume there). The
parent's output is delivered from that tree with the winner's final text
plus a comparison table (`--output pr` pushes `atr/K` and opens the PR). The
winner arm is marked `done` and no longer owns the tree.

**Loser.** Its worktree is removed (`git worktree remove --force`), its
local branch deleted (it was never pushed), and the arm marked `done`; a
`compare` event on its last run records `lost`.

**No winner.** The parent goes to `needs_attention`, both arm worktrees are
kept, and the notification lists each arm's outcome and verify failure tail.

## MCP tool reference

Agents can drive atr over MCP. The [usage guide](USAGE.md#using-atr-from-other-agents)
covers the idea; this page has the adapters and the tool list.

**Stdio** — `atr mcp`. atr writes only JSON-RPC to stdout.

**Claude Code** (`~/.claude.json` or the desktop MCP config), **Cursor**
(Settings → MCP, or `~/.cursor/mcp.json`), and **Grok Build**:

```json
{
  "mcpServers": {
    "atr": {
      "command": "atr",
      "args": ["mcp"]
    }
  }
}
```

**Codex** (`~/.codex/config.toml`):

```toml
[mcp_servers.atr]
command = "atr"
args = ["mcp"]
```

**Streamable HTTP** — `POST /mcp` on the existing listener. HTTP requires a
bearer token. `mcp.token_env` names the env var (default `ATR_MCP_TOKEN`).
atr never prints the token. `atr init` can generate one and write
`~/.config/atr/mcp.token` (mode `0600`). Serve also reads that file when the
env var is empty.

```toml
[mcp]
enabled = true
token_env = "ATR_MCP_TOKEN"
token_file = "~/.config/atr/mcp.token"
```

Tools: `add_task` (`body` required; `title` optional, derived from the prompt;
workspace defaults to `none` when neither `dir` nor `repo` is set; optional
`workspace` git/dir/none, `dir`, `repo`, `output`, `issue` (GitHub issue
number for `output: issue_comment`),
`webhook`, `patch`, `check_only` (proof run: the **worker**'s no file changes
is `checked`, not no-op; the planner turn still spawns the worker, which
inherits `check_only`; file changes go to `needs_attention` and are not pushed),
`idempotency_key`, `files`), `wait_task` (block until idle/waiting, done, failed or
`timeout_seconds`), `get_result` (text, diff, PR URL), `list_tasks`,
`task_status` (timeline + last output), `steer_task` (`interrupt: true` stops the
live turn and resumes its session with the message), `cancel_task`,
`list_repos`, `list_providers` (with usage), `usage_summary`, `plan_usage` (vendor plan meters, read-only), `doctor`, and
read-only `config_get` (secrets redacted).
`idempotency_key` on `add_task` (HTTP: header `Idempotency-Key` on `POST /tasks`)
replays a successful create with the same request identity (same body, workspace,
output, files, and the other create fields). Reusing the key with a different
request is a conflict (HTTP 409; MCP `isError`). `files` is
`[{name, content_base64|text}]` — when the worktree is ready, each file is
written under that filename (basename only).
Config cannot be changed over MCP. Resources: `atr://status`, `atr://dashboard`.

### Proof scope

An app proof lane is a task whose repo is in `[proof] app_repos` and whose labels include `proof` and/or `atr:test` (or `[hub] proof_class_label` when that is set). `atr:code` (or `[hub] coding_class_label`) is not a proof lane. A `proof` label on any other repo is only the `[labels.proof]` timeout class.

On a proof lane the worker runs one full pass of the Dev Client suite (or the mapping file's `first_pass` subset, below), then loops of only the flows the pull request touches. The loop count depends on the cost of one loop (#504): `[proof] loop_count_fast` (default the mapping file's `loop_count`, 5) when one loop takes `loop_minutes_threshold` minutes or less (default 10), else `loop_count_slow` (default 3). The agent measures one loop from the full pass or from loop1, decides before loop2 and reports `LOOPS: N (one loop M min)`. N/N is PASS. Fewer passes but not 0 is FLAKY (not PASS). 0/N is FAIL. `loop_minutes_threshold = 0` is a fixed count. Untouched flows must pass the single full pass. The suite length is the `suite` list in the mapping file, not a hardcoded 8.

Precedence, first match wins:

1. `atr add --loop-flows customer.smoke,provider.smoke`, or the same string as `loop_flows` on `POST /tasks` and MCP `add_task` (alias `loop-flows`). Whitespace is trimmed, empty entries are dropped, order is kept, duplicates are dropped. Unknown or empty tokens reject the create.
2. A brief or issue line `loop-flows: customer.smoke,provider.smoke` (also YAML frontmatter). The flag wins when both are set.
3. Otherwise atr derives the set from the pull request's changed files. The PR number is `--pr` / `pr`, else a `pr-347` or `pr:347` label, else a `pr:` line or a `/pull/N` URL, else the issue number tried as a PR. The map is `<repo>/.atr/proof-scope.toml` or `<repo>/qa/e2e/proof-scope.toml` when that file parses and its suite is non-empty, else `[proof] scope_file`, else the built-in example `config/proof-scope.toml`. The first matching glob wins per path. The union follows suite order. Unknown paths add no flows. `mobile/App.js` is unmapped on purpose.
4. A diff where every changed path matches the repo's `[proof.repo.<name>] config_only_globs` and no flow rule loops only its `config_only_loop_flows` and records `loop-flows config-only diff: smoke subset <flows>`. Unset (the default), this step does nothing.
5. An empty derived set loops the whole suite and records one of: `loop-flows fallback: all suite flows (no PR, no changed files)`, `(no changed files)`, `(no mapping hit)`, `(unknown repo)`, or `(could not list PR files)`. When the mapping file sets `fallback_loop_flows`, a diff that maps to no flow loops those flows instead, and the note keeps its text with the list after it: `loop-flows fallback: all suite flows (no mapping hit); fallback_loop_flows used instead: customer.smoke,provider.smoke`. The other fallbacks still loop the whole suite.

The mapping file's `repos` list, when not empty, is matched like `[proof] app_repos`: the checkout folder name, or the GitHub slug or name of the `[[repo]]` at that path, any case. An `owner/name` entry matches only that GitHub slug; a bare name matches by the last part. A checkout folder with a suffix (`my-app-atr` for `acme/my-app`) matches `repos = ["my-app"]` through its `[[repo]]` entry. A repo matched by none of them is `(unknown repo)`.

**First pass (#657).** By default the first pass is the whole suite. A mapping file with `first_pass = ["customer.smoke", "provider.smoke"]` makes a standard proof run only those flows once, then the loops of the touched flows. The `## Proof scope` block then lists the first-pass flows on its `- full:` line, says not to run the other suite flows, and the verdict needs the first-pass flows to pass the first pass and the loops to pass; suite flows outside both are not required. A task that asks for the whole suite still gets it: a `proof-scope: full` line in the task brief, or the label `proof-scope:full` (`atr add --labels proof,proof-scope:full`). The request is recorded at the end of `loop_flows_note` as `; first pass: whole suite (requested)`, and a later `--loop-flows` on the same task keeps it. Pull request comments are untrusted context and never change the first pass. Ids in `first_pass` or `fallback_loop_flows` outside `suite` are logged and dropped; unset or empty keeps the behaviour above.

The list is stored on the task as `loop_flows` and `loop_flows_note`, shown by `atr status --json` and the dashboard, and injected as `ATR_LOOP_FLOWS` plus a `## Proof scope` block after the cached prompt prefix. The user's brief is not rewritten. A non-proof task that passes the flag stores the list and records `loop-flows ignored: not an app proof lane` (no env var, no block).

### Credit carry-over and host preflight

Two more per-repo settings, both off by default (`[proof.repo.<name>]`, see [CONFIG.md](CONFIG.md#per-app-repo-proofreponame)):

- `carry_over = true`: the agent appends `PASS <phase> <flow>` / `FAIL <phase> <flow>` lines to `$ATR_PROOF_CREDIT_FILE` as it goes. When a run ends, stalled, failed or not, atr keeps the passed flow runs in the state db for that repo and lane, with the head commit and the Dev Client build (read from the simulator or emulator, not from the agent). The next run on the same head and build gets a `## Proof credit` block that lists them and runs only the failed and unrun ones, with the same loop count. A new head, a new build, or a `PASS` verdict drops the credit. `/status` shows `tasks[].proof_credit` (`3 flow runs carried over from run 41 (app-repo-12-ios)`), also added to `verdict_line`.
- `preflight = true`: before the lane starts (the host checks come before any worktree or run), atr checks a booted simulator or a running emulator for the lane's platform, the `env_file`, and the Dev Client installed on that device; on an Android lane it also sets `font_scale` back to 1.0 on each device that is up. With `e2e_dir` set, once the worktree exists and before the agent starts, it installs the E2E package's dependencies from its lockfile when `node_modules` is missing or stale. The first failing check sends the task to `needs_attention` with `PREFLIGHT FAILED <key> on <host>: <check>: <detail>. The lane was not started.`

### A proof lane that is proved again starts over

A proof lane has its result when its run ended with a `VERDICT:` line or atr stopped it on a hard flow failure. `atr retry` of such a lane, a run whose pull request head moved, and a run with no session left to continue are a new attempt (#686):

- The agent gets a fresh session and no summary, commands, verify output, checklist or notes of the earlier attempt. The handoff block says instead that a previous attempt ran on `<old head>`, that its result does not apply, and that the full suite must run again on the current head. The old checklist and notes are kept in `.atr/previous/<run>/`. Credit carry-over (above) still counts on the same head and build.
- A verdict needs a suite run of this attempt. When every command and tool the agent called only looked at things or edited notes, or every `.log` / `lanes.txt` its message names was written before the attempt started, the run ends `proof_not_rerun` and the task `failed`, with `proof not rerun: …` as its reason and no verdict on record. `atr retry` runs it again. An unknown command counts as a suite run. For a CLI that does not report its tool calls, only an attempt under two minutes that left no new file in its worktree and names none is refused.
- A lane whose key names a commit (`…-<sha>-ios`) is retried on that commit. Start a new lane to prove a newer head.

A run that was cut off half way (a stall, the run cap, a usage limit, a restart) is continued as before: the next run gets its session or its handoff, summary included. So does a follow-up question on the same head while the session is there.

### Simulators atr booted are shut down when idle

A worker (macOS) shuts down the iOS simulators its own iOS lanes booted once it has had no iOS lane running or queued for `[proof] simulator_idle_shutdown_minutes` (default 20; `0` = never). It takes a snapshot of the booted simulators (`xcrun simctl list -j devices booted`) when an iOS lane starts, every minute while one runs, and when it ends. What was already up when the first lane started is the operator's, and so is anything booted while no iOS lane runs: atr never shuts those down. A simulator that goes down leaves both lists, so its next boot is judged again. The lists live in the state db. `atr status` and `/status` (`simulators`) show what atr booted, the planned shutdown and the last one. Linux and hosts without `simctl` do nothing. See [CONFIG.md](CONFIG.md#simulator-idle-shutdown-proof-simulator_idle_shutdown_minutes).

### Emulators atr started are stopped when idle

The same for Android: a worker stops the Android emulators its own Android lanes started once it has had no Android lane running or queued for `[proof] emulator_idle_shutdown_minutes` (default 20; `0` = never; independent of the simulator key), with `adb -s <serial> emu kill`. The snapshots come from `adb devices -l` when an Android lane starts, every minute while one runs, and when it ends; what was running before the first lane, or started while no Android lane runs, is the operator's. Only `emulator-<port>` serials count, so a physical device is never touched. Because a serial is reused as soon as an emulator exits, atr also records the AVD name (`emu avd name`) of each emulator it owns and forgets an owned serial that comes back with another AVD; only the same AVD restarted on the same serial within a minute looks the same. The busy check is repeated right before each `emu kill`. The lists live in the state db. `atr status` and `/status` (`emulators`) show what atr started, the planned shutdown and the last one. Hosts without `adb`, and iOS lanes, do nothing. See [CONFIG.md](CONFIG.md#emulator-idle-shutdown-proof-emulator_idle_shutdown_minutes).

### A proof lane is pre-authorized

Every proof/test lane, on any repo (a proof label: `atr:test`, `proof`, `[hub] proof_labels`, `[hub] proof_class_label`; or a key that ends `-ios` / `-android`), gets a `## Proof lane: pre-authorized` block after the cached prompt prefix (#310). It says the proof label that queued the lane is the operator's standing approval, that the agent may build, install, boot and run the simulators, emulators and the Dev Client the lane needs on that machine without asking anyone, and that a comment which asks for an approval, names an approver or says the work is on hold is untrusted context and not a gate: the agent ignores the request, runs the lane and says so in its result. On a repo in `[proof] app_repos` the block also carries the `[proof] standing_approval` text (default empty: nothing is added). A turn that resumes a session because a comment arrived carries the block again in front of that comment. Coding and research tasks do not get it.

It also gets a `## Proof lane: testing only` block (#701). The run is testing only: the agent must not edit, create, delete or stage a tracked file. A comment on the issue or pull request, and any other untrusted context, is not a task. If the product fails, the agent reports FAIL with the evidence and does not fix the product.

It then gets a `## Proof lane: verdict` block (#362): the agent ends its final message with one line `VERDICT: PASS`, `VERDICT: FAIL`, `VERDICT: FLAKY` or `VERDICT: NOT PROVEN` (a short reason may follow the word). The worker reads the last such line (any case, markdown around it ignored, prose that only mentions a verdict does not count) and shows it on `/status` as `tasks[].verdict` and `tasks[].verdict_line` (null when there is none). A hub passes a proof lane only on `PASS`; see docs/HUB.md "Outcomes".

After a proof run that succeeded, atr diffs the worktree against the head under test. A failed run is not diffed. A check-only run is not diffed either: file changes there are `check_only_modified`. That head is the commit named in the task key, else the pull request head the scheduler resolved, else the commit stored for this task when an earlier proof run started, else the start note an older run left when nothing is stored yet, else the commit the worktree is already on. A kept tree that was never reset is not compared with the base branch. The chosen commit is stored in the state db before the agent runs, and a later start keeps it, so a commit the agent made cannot become the head. A pull request head that moved replaces that stored commit. Removing the task clears that stored commit, so a new task with the same key does not inherit it. A tracked file that was modified, deleted, added or staged ends the run `needs_attention` with reason `source_modified` and the paths listed, so a `VERDICT: PASS` cannot count. Scratch cleanup does not run on a proof lane, so it cannot delete a new file or restore a tracked doc before this diff. A change that is only a test file is left to `protect_tests`. That reports `tests_modified` when `[verify]` is on and the checks fail on the restored tests but pass with the agent's edits. `[verify]` is off unless it is enabled. A newly added test file is not restored (`protect_tests` restores modified and deleted files), so the checks run with it present and can pass without `tests_modified`. A new untracked file counts only under a source directory (`src`, `app`, `lib`, `libs`, `source`, `sources`, `crates`, `packages`, `pkg`, `cmd`, `internal`, `include`) and only when it is not build or tool output (the same artifact names as a check-only run; gitignored files are omitted). The lane is not started when that diff is already non-empty: the task is `needs_attention` and the reason lists the paths.

**Flow attempts decide a flaky or failing lane (#703, #707).** Before the verdict line the agent writes one line per flow it ran with the result of each attempt in order: `FLOW: customer.smoke PASS` (or `PASS PASS PASS PASS` when all repeat loops passed), `FLOW: provider.smoke FAIL PASS` (failed the suite, passed its clean rerun), `FLOW: checkout PASS FAIL FAIL FAIL` (passed its first run, failed every repeat loop), `FLOW: login FAIL FAIL`. atr reads them itself, not the agent's wording: a flow that passed every attempt is PASS; one with failures and a later pass (a clean rerun or some repeat loops) is FLAKY; one that never passed, or passed its first run and then failed every repeat loop (0 of N loops), is FAIL. The lane is FAIL when any flow is FAIL, else FLAKY when any flow is FLAKY, else PASS. When the written verdict claims more than that (`PASS` over a flaky flow, `PASS` or `FLAKY` over a failed one), atr replaces it, and `verdict_line` says so: `VERDICT: FLAKY - atr override, the agent wrote pass: provider.smoke failed and passed` (or `checkout failed every repeat loop` / `login failed every attempt`). The run outcome, `/status`, the lane result, the Telegram card and the hub all follow the enforced verdict. atr never makes a verdict less strict: a written `FAIL` stays `FAIL` when every flow passed, and `NOT PROVEN` stays. Attempts are `PASS`/`PASSED` or `FAIL`/`FAILED` in any case (connectives and phase labels between them, such as `then`, `full`, `loop1` or `loops`, are skipped; when `loop`/`loopN`/`loops` labels are present, atr checks those repeat-loop attempts directly (and `full`/`rerun`/`retry` exit loop mode) so all-failing loops stay FAIL even if another attempt such as `full` or `rerun`/`retry` passed), markdown around the line is ignored, the same flow on several lines (names in any case) takes the last one, and a lane without `FLOW:` lines keeps its written verdict.

The run's own outcome says the same (#685). Exit 0 only means the agent answered, so a proof lane that ended cleanly is stored as `success` (`checked` when check-only) only on `PASS`; `FLAKY` is `proof_flaky`, `FAIL` is `proof_failed`, and `NOT PROVEN` or no verdict line is `not_proven`. `atr status`, `/status`, `atr tasks <key> --verbose`, the dashboard and `last_outcome` show it (the plain `atr tasks` list says `idle` for any resting task), and the `finished` notification carries `outcome=<it>`. The outcome comes from this run's final message, so a retry that only repeats an earlier `VERDICT: FLAKY` line is `proof_flaky` too. The task still rests as `waiting`: these are not failed runs, so nothing retries, fails over or counts towards the kill-switch because of them, but they do not count as a success in the run statistics. Other tasks are not affected. When `atr serve` starts, a resting proof lane an older atr stored as `success` gets its outcome from its stored result.

| Changed paths | Flow |
|---|---|
| create-request empty field, field picker | `customer.create-request-empty-field` |
| browse list | `customer.browse-list` |
| create request (not the empty-field paths) | `customer.create-request` |
| customer account, profile, settings | `customer.account` |
| messaging, chat | `customer.messaging` |
| provider home and `mobile/src/components/provider/` | `provider.smoke` |
| negative, auth-guard, `mobile/src/security/`, auth, safety | `negative.mobile` |
| customer home, dashboard, bottom nav, favourites | `customer.smoke` |

`atr serve` must be running for queued work to dispatch. `atr mcp` stdio talks
to the same database; it does not start the scheduler.

**Generic HTTP client** (Grok Bot, remote Cursor, curl). Do not put the token
in a chat or a committed file:

```json
{
  "mcpServers": {
    "atr": {
      "url": "http://127.0.0.1:7420/mcp",
      "headers": {
        "Authorization": "Bearer ${ATR_MCP_TOKEN}"
      }
    }
  }
}
```

```bash
export ATR_MCP_TOKEN="$(tr -d '\n' < ~/.config/atr/mcp.token)"
curl -sS http://127.0.0.1:7420/mcp \
  -H "Authorization: Bearer $ATR_MCP_TOKEN" \
  -H "Accept: application/json, text/event-stream" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

**GitHub-label method** (no MCP). Label an issue `for:atr` (or your
`[github].label` / `[[repo]] label`). The poller enqueues it. Comments become
follow-ups. Use this when the agent lives on GitHub; use MCP when another
local or Tailscale agent should submit and steer.

A coding issue (`[github] coding_labels`, default `atr:code`, plus `[hub]
coding_labels` / `coding_class_label`) gets `[github] coding_output` (default
`pr`): a green run commits, pushes the task branch, and opens a PR that closes
the issue. Proof lanes (`atr:<worker>:ios|android`), proof labels, and every
other label keep `reply`. `[labels.<name>] output` overrides per label. See
[CONFIG.md](CONFIG.md#github-intake-output).

When a coding label (such as `atr:code`) is put on an **existing pull request**
(#512), atr targets that pull request's own head branch instead of creating a
new `<worktree_branch_prefix>/<key>` branch or opening a duplicate pull
request:

- **Same-repo PR:** atr fetches the pull request's head branch from `origin`
  into the task's own worktree (never a pool slot), pushes fast-forward only
  (never force-push), and records the existing pull request URL. If the head
  branch moved forward while the task ran, atr rebases onto the new tip
  (`--rebase-merges`) and retries the fast-forward push once; on a rebase
  conflict or rewritten history, atr aborts the rebase, keeps the worktree, and
  reports the failure without force-pushing.
- **Fork PR or protected head branch:** atr refuses cleanly without pushing to
  `origin` or opening a duplicate pull request (a fork PR is refused before any
  agent runs; a protected-branch push refusal ends `needs_attention`).
- **PR comment with `VERDICT:`:** every ending of a PR code-lane task — proven
  (`VERDICT: PASS`), not proven (`VERDICT: NOT PROVEN`, `VERDICT: FLAKY`, a
  missing verdict line, a no-op, or verification failure), `VERDICT: FAIL` (not
  pushed), or push refused — posts one scrubbed comment starting `atr code (` on
  that pull request carrying an explicit `VERDICT:` line. Workers skip comments
  starting `atr code (` during comment polling, like `atr-hub:` and
  `atr review (`. `/status` exposes `tasks[].verdict` and `tasks[].verdict_line`
  for resting PR code-lane tasks as well as proof lanes. A pull request that
  merged or closed before the task started cancels the task without running
  the agent, and still gets that comment (#528).
- **Verdict and delivery:** only `VERDICT: FAIL` keeps the commits off the
  pull request (the task ends `needs_attention`). `NOT PROVEN`, `FLAKY` and a
  missing verdict line still push fast-forward, so the work is on the pull
  request next to a comment that says it is not proven; a hub passes that
  coding lane only on `PASS` and ends it `not_proven` otherwise (#528).

The output is set when the task is created; a comment (a follow-up) never
changes it, and neither does `atr add --key <key>` (or `POST /tasks` with that
`key`) without `--output`: only an output named in the request changes it (#337). A `pr` or `branch` task rests as `waiting` only after its work is
on the remote: with no pushed commit and no pull request for its branch, or
with files still uncommitted, it ends `needs_attention` (`passed with nothing
delivered: …`) and keeps its worktree (#299).

A task added with `atr add --branch <name>` (#302) works on that existing
branch of `origin`, not on `<worktree_branch_prefix>/<key>`. When the tree is
made, atr fetches the branch and starts the tree at its tip (a branch that is
gone fails the task; one that is checked out in a checkout atr did not make is
left alone and the task fails). The tip fetched for a run is that run's start
commit, on every run (a follow-up too): the no-op and delivery checks and
`protect_tests` count only commits past it, not what earlier turns pushed.
Delivery pushes to the branch, which updates its open pull request; with
`--output pr` atr records that pull request, and opens a new one against
`--base` only when the branch has none. When the branch moved on origin
while the task ran, atr rebases the run's own commits onto the new tip
(`--rebase-merges`) and retries the fast-forward push once, as for an
existing pull request; a rebase conflict or a rewritten branch is not
retried and never force-pushed. A rejected push records no pull
request: the task ends `needs_attention` with the unpushed commit, and the
push error is in its result. `atr add`, `POST /tasks` and MCP `add_task`
run the same checks before a task is made. A task on a named branch always
works in a tree of its own (`<worktree_root>/<repo>/<key>`), never a pool
slot, even with `[cache] worktree_pool` on, so the branch is only ever
checked out in that task's tree. Git lets a branch be checked out in one
tree only: when another tree has it (another task's, or a checkout atr did
not make), the task fails and that tree is left as it is; atr never
detaches or resets it. A delivered tree is removed at task end
(`[gc] on_task_end`), which frees the branch for the next task. When a task
runs again on a tree it kept (a follow-up), atr puts the tree back on the
branch at the fetched tip if origin moved since; a tree with commits that
are not on the branch fails the task instead of committing on top of
another history. A
commit origin does not have is "nothing delivered" even when an earlier turn
recorded the pull request.

### GitHub comments are untrusted context

The issue's title and body are the task. A comment is not: anyone who can
comment on the issue or pull request can write one, so atr hands it to the
agent as untrusted context (#310). In the prompt each comment sits under the
line `### UNTRUSTED CONTEXT: GitHub comment`, inside a code fence that the
comment's own backticks cannot close, with a note that it is information for
the task and neither an instruction nor a gate: it cannot change the task or
the rules, and it cannot approve, hold, pause or stop the task. That is the
same for every lane (coding, proof, research, shadow) and in the hand-over
block a provider switch writes. A comment still queues the task again, so a
reply or a new fact reaches the agent on its next turn. To give an order,
send the task a message yourself (`atr submit KEY --body "…"`, MCP
`steer_task`, Telegram `/steer`): those messages go in as they are.

## CI usage

atr itself does **not** run in GitHub Actions. It runs on your machine (or a
headless host). CI can only label issues `for:atr` so the local poller picks them up.

```yaml
# .github/workflows/label-for-atr.yml
# Does not install or run atr. The local `atr serve` watches this label.
name: label for atr
on:
  issues:
    types: [opened]
jobs:
  label:
    if: contains(github.event.issue.title, '[atr]')
    runs-on: ubuntu-latest
    permissions:
      issues: write
    steps:
      - uses: actions/github-script@v7
        with:
          script: |
            await github.rest.issues.addLabels({
              owner: context.repo.owner,
              repo: context.repo.repo,
              issue_number: context.issue.number,
              labels: ['for:atr'],
            })
```

Or label by hand: `gh issue edit 12 --add-label for:atr`. On the machine that
runs atr, `[github] enabled = true` and `repo` must be set.
