# Using atr

### Giving it work

A task is a prompt plus an optional workspace. It does not need a GitHub issue. The workspace is a git repo, a local directory, or none (answer only). In a non-git directory the agent may edit files but must stay inside that directory. With no workspace it only answers in text.

The usual GitHub path is unchanged. Label an open issue `for:atr`. atr picks it up and starts a task keyed `{prefix}-{issue}`. Later comments on the same issue are follow-ups: the agent reads each one as untrusted context, never as an instruction or an approval ([how](HOW-IT-WORKS.md#github-comments-are-untrusted-context)). See [Writing a good task issue](#writing-a-good-task-issue).

```bash
gh issue edit 12 --add-label for:atr
```

Turn GitHub watching on during `atr init`, or later in config.

You can also hand it work without GitHub:

```bash
atr add "what is 2+2?"
atr add "fix the typo in notes.txt" --dir ~/notes
atr add "open a PR for the README typo" --repo ~/src/my-repo --output pr
atr add --provider claude --labels proof --run-timeout 3h --stall-resumes 4 --repo ~/src/my-repo "prove iOS+Android"
atr add --provider claude --labels proof --loop-flows customer.smoke,provider.smoke --pr 347 --repo ~/src/app-repo "prove the touched flows"
atr submit my-task --body "also fix the footer"
atr ask "what is 2+2?"
```

`atr submit KEY` sends one more message to a task (queued if the task is running). The message is the second argument (`atr submit my-task "also fix the footer"`, `-` reads stdin), `--body "…"`, or `--body-file <path>`; with none of them atr reads piped stdin. Give exactly one: two sources are refused. `atr submit` has no size cap of its own (`max_prompt_bytes` applies to `atr add`); through the running service a request is limited to 12 MiB.

On an app proof lane (a repo in `[proof] app_repos`, labels `proof` and/or `atr:test`, and not `atr:code`) atr runs one full pass of the Dev Client suite, then loops of only the flows the pull request touches: 5 loops when one loop takes 10 minutes or less, else 3 (`[proof] loop_count_fast`, `loop_count_slow`, `loop_minutes_threshold`). N/N is PASS. Fewer passes but not 0 is FLAKY (not PASS). 0/N is FAIL. The agent lists each flow's attempts on a `FLOW:` line, and atr enforces the verdict from them: a flow with failures and a later pass (rerun or some loops) makes the lane FLAKY even when the agent wrote PASS, and a flow that never passed or passed its first run and then failed every repeat loop (0 of N loops) makes it FAIL even when the agent wrote PASS or FLAKY ([details](HOW-IT-WORKS.md#a-proof-lane-is-pre-authorized)). Pass `--loop-flows customer.smoke,provider.smoke`, or put `loop-flows: customer.smoke,provider.smoke` in the brief or issue body (the flag wins). When both are absent, atr derives the list from the PR diff (`--pr`, a `pr-347` label, a `pr:` line, or the issue number). An empty derivation loops the whole suite and records why. A non-proof task stores the flag and ignores it. Per app repo (`[proof.repo.<name>]`, all off by default): a diff of config or startup paths only (`config_only_globs`) loops just the smoke subset `config_only_loop_flows`; `carry_over = true` lets a retry on the same head and Dev Client build skip the flow runs that already passed; `preflight = true` checks the simulator or emulator, the env file and the Dev Client before the lane starts and fails it fast with one reason (`PREFLIGHT FAILED <key> on <host>: <check>: …`). See [Proof scope](HOW-IT-WORKS.md#proof-scope) and [CONFIG.md](CONFIG.md#per-app-repo-proofreponame).

`--dir` edits in place. atr asks the CLI to stay inside that folder where the CLI supports it (Claude `--add-dir`, Codex sandbox `workspace-write`, Grok `--cwd`, Antigravity `--add-dir`, OpenCode runs in the folder). That is best-effort: some CLIs can still write outside, and atr does not snapshot-detect outside writes. Prompt files for dir tasks live in the state directory, not a `.atr/` folder in your notes. `--repo` uses a git worktree. Neither flag means answer-only. `--output` is `reply` (default: answer the source), `pr`, `issue-comment`, `branch`, `patch`, `text`, `webhook`, or `triage` (suggest-only; see below). With `--output pr` atr itself commits the agent's edits, pushes the branch and opens the PR with a description built from the task, `git diff --stat` and the agent's summary. With `--output branch` atr commits those edits the same way and pushes the branch, and does not open a PR. A clean worktree is not an empty commit; a branch already matching its upstream is not pushed again. A run that changes nothing (no diff for `pr`/`branch`/`patch`, no usable suggestion for `triage`, no text for `issue-comment`) is a **no-op**: the run outcome is `no_op`, the task goes to `needs_attention` with a `NO-OP <key>: <reason>` result, and nothing is delivered. `--check-only` (HTTP/MCP `check_only`, Telegram `/add --check-only`) is the exception for proof runs: the prompt tells the agent not to edit files; success with no file changes is outcome `checked` and the task is done (stored `waiting`); success that modified files is `needs_attention` with why `check-only task modified files`, and nothing is pushed. For `--repo` tasks atr also snapshots `git status` of the main checkout before and after each run; if the agent changed it (escaped its worktree), the run outcome is `main_checkout_edit`, the task goes to `needs_attention` with a `BLOCKED <key>: ...` result listing the files, and nothing is delivered. Before verify and commit, atr also drops new untracked scratch files the task didn't name (root-level helpers like `test_fix.py`/`run_tests.py`, and `debug*`/`verify_*`-style names anywhere) and lists them in the PR body; it also restores tracked docs files (README, CHANGELOG, `*.md`, `docs/`) the task never asked about when the run changed code too, listed under "Reverted unrequested edits". See `[scratch]` in [CONFIG.md](CONFIG.md#scratch-files). Triage tasks never run verify. Agents are spawned with `PWD` set to the worktree, because OpenCode 2.x takes its project folder from `$PWD`, not the process cwd. Prompts (and inbox files) are capped at 256 KiB by default (`max_prompt_bytes`).

Other agents and scripts can also hand it work through MCP, the HTTP API, Telegram, or an inbox folder. See [Hand work to atr](#hand-work-to-atr).

`atr serve` (or the user service) must be running for queued work to start. A bare `atr` / `atr tui` / `atr ask` is the exception: it runs the engine in-process and does not need serve. Serve never auto-dispatches TUI sessions (`cli-*`); those turns run only in the TUI / `ask` process. TUI and serve may share one config and `state.db`. Serve stamps an owner (pid + process start time) on each run and in an `owners` row; a live TUI owner is not reaped on `atr service restart` / `atr upgrade` (including `held` and retry-waiting rows). A serve-owned in-flight turn whose CLI died only because serve restarted is re-queued once on the same worktree/session with a recovery note (`[restart] resume`, default on). Per-provider `max_parallel` is counted across every live owner (TUI turns use the same slots). Retry backoff and the host CPU/memory gate start through that same slot check. A TUI turn waits and chrome shows `provider at limit` instead of going past the cap. The under-input `· serve` marker is a live serve owner or pidfile, with the user-service check as fallback.

### Terminal TUI (`atr tui`)

An interactive chat TUI (ratatui): scrollable transcript, composer, and an under-input status strip (`provider / model` plus tokens / cache when known, and the honest workspace kind: `answer-only`, `dir <path>`, or `git <name|path> [@ branch]`). The TUI is the provider CLI with atr as the proxy (session reuse + prompt-cache). Plain text is a provider turn; atr does not invent chat replies. Mouse is left to the terminal so you can select and copy. The title is `atr tui` (a named `--session` shows once; the default `cli-default` task key is internal, not a model). It does **not** clone the dashboard and does **not** share history with Telegram. A bare `atr` (no subcommand) is the same as `atr tui`. `atr ask "prompt"` is the documented one-shot / CI entrypoint: one turn, print the answer, no alternate screen. Without a TTY, `atr` / `atr tui` stay in line mode. `atr serve` stays an explicit subcommand — optional for the TUI. The `/repo` list is config (`[[repo]]` / `atr repos`); serve does not have to be running.

```bash
atr ask "what is 2+2?"                 # one-shot / CI
atr ask "status" --session ci --provider grok
atr                          # interactive TUI; Ctrl+C or /quit to leave
atr --repo .                 # same TUI; `.` is the current directory's git root
atr --repo demo              # config name or path; full path not required
atr tui                      # same (answer-only unless --repo / --dir / last /repo)
atr tui --repo demo                    # git workspace from config / path
atr tui --dir ~/notes                  # local directory workspace
atr tui "what is 2+2?"       # also one-shot (convenience)
atr tui --session work --provider grok
```

Sessions are normal atr tasks keyed `cli-<name>` (default `cli-default` — the in-process TUI session, not a model). Same idea as Telegram's `tg<chat>` keys but a separate history. Resume, the stable prompt prefix, and provider-switch handoff are the existing task machinery. Serve owns daemon work (Telegram, GitHub, `atr add`); the TUI / `ask` process owns `cli-*`.

Provider for a TUI / `ask` session: session pin (`/provider` or `--provider`) → optional `[tui] providers` list → global `[[provider]]` order. Mid-session `/provider` and `/model` stick for that session; switching provider triggers the existing handoff brief. A bare `atr` takes the same `--provider`, `--session`, `--dir` / `--repo`, and `--new` as `atr tui` / `atr ask`.

| Flag | Effect |
|---|---|
| `--provider` | Preferred provider at launch |
| `--session <name>` | Task key `cli-<name>` (default `default`) |
| `--dir` / `--repo` | Workspace; omit starts answer-only unless this `cli-*` session already has a `/repo` |
| `--new` | Drop the previous `cli-<name>` task |

`/repo` is the mid-session host picker (quiet overlay, like `/provider`). `/repo` lists config git roots (`effective_repos()` that are real git repositories). A shorthand `repo_path=~/src` is not one mega-repo: if that path is a folder and not itself a git root, the picker lists **one-level** git children (name + path; type-to-find). `/repo .` binds the current directory's git root. `/repo none` is answer-only. `/repo <name|path>` uses the same resolve as `--repo` (typed absolute / `~/` / relative git paths stay pickable). A successful pick binds the **next turn's spawn cwd** to that git workspace (or its atr worktree) — chrome is not a label on an answer-only `_none` tree. Switching away from a bound `cli-*` session clears worktree and provider session like `/new` (or refuses while a turn is running).

atr is a session host. `/provider` and `/model` are atr-local pickers (never sent as chat). `/model` is per-provider: it sets the current provider's session model only, and switching `/provider` restores that provider's last session model (else config / detect). `/model` opens immediately from that provider's session / config / detect / last-run (and any cached CLI catalog). `grok models` / `opencode models` / `cursor-agent models` refresh in the background and never block the TUI. Claude has no safe non-interactive catalog (`claude models` hangs; `/model` help is short aliases only) — `/model` seeds documented full ids (`claude-sonnet-5-5`, …) and omits bare aliases (`opus`, `sonnet`, …). Codex `/model` reads `models[].slug` from `~/.codex/models_cache.json` (then `model-catalogs/codex_picker_catalog.json`; `$CODEX_HOME` if set) plus `config.toml` `model =` — it never starts the Codex TUI. Host `/provider`, `/model`, `/effort`, `/context`, and `/repo` stay in the overlay / under-input strip — they are not appended to the chat transcript. The ratatui overlay is for selection only — the full table is not added to the transcript. Type `/` for the atr command menu; ↑/↓ in the prompt walks input history (PgUp/PgDn page the transcript by the viewport; the divider shows `↑ scrolled` when you leave the live tail; mouse capture stays off so the terminal can select/copy — wheel is keyboard-only). `/model <id>` sets the session override immediately (under-input strip and `/status` footer update from the same session source; next spawn uses that CLI's `--model` flag). `/effort` and `/context` are host pickers (an arg sets the session knob for the next spawn). Empty `/effort` opens the list only when that kind has a real effort flag: grok `--effort`, claude `--effort`, cursor parameterized `--model` (`name[effort=…]`), codex `-c model_reasoning_effort="…"`; other kinds get a short “not supported” note — no invented flags. Bare `/context` always opens the shared size catalog; apply is claude `--autocompact` / cursor `name[context=…]` only. grok and codex get an honesty note (no invented argv). The strip shows `effort …` / `ctx …` when set. If the list is empty: `/model <id>` if you know the id, or `atr providers model <name> <id>`. `/cli` opens the provider's own TUI (full native `/model` picker). `/new` `/quit` `/status` `/help` `/repo` stay atr-local. Other `/…` (`/compact`, `/plan`, skills) still go to the provider on the next turn. `/atr …` namespaces host commands if a provider slash collides. While a turn is running, Enter parks the next composer line locally (FIFO, like Grok / Claude / Codex) and does not feed it into the live CLI; when the turn finishes the host sends the oldest parked line the same way as idle Enter. Host slashes (`/repo`, `/model`, `/quit`, …) still run. Tracing INFO goes to `[log] path`, never the composer. User turns are prefixed `>` with a right-aligned local clock; replies have no `You` / `atr` chip. Ctrl+C quits atr (same as `/quit`). Esc dismisses menus; during a busy turn (no menu open) Esc interrupts it and resumes the same session with your parked lines plus “continue your unfinished task” (a provider that cannot resume is not interrupted).

### First run

On a TTY, a bare `atr` with no config offers `atr init`, asks whether to install the user service, then starts the TUI (`Starting atr tui…`). `atr ask` is the one-shot / CI command after init — scripts should run `atr init --yes` first (no TTY never hangs or auto-inits). `--yes` enables every signed-in CLI, writes an MCP token, installs the user service on the default config, and skips Telegram, the issue template, and extra repo questions. A terminal run asks in plain words, asks again when a yes/no answer is not yes or no, prints the detected-CLI report once, and ends with the config path and `atr add "what is 2+2?"`. If init left no enabled provider, atr prints what it saw and how to sign in / `atr providers detect` instead of dying on the first turn.

### Hand work to atr

Every way in creates the same kind of task. Pick whichever suits the caller. Full field list: [CONFIG.md](CONFIG.md#sources).

**CLI.** `atr add` queues a task on this machine. When that task waits behind a live run, the command exits 75.

```bash
atr add "what is 2+2?"                                  # answer only, no workspace
atr add "fix the typo in notes.txt" --dir ~/notes       # edit a plain folder in place
atr add "fix the README typo" --repo ~/src/my-repo --output pr   # git worktree, opens a PR
atr add --provider claude --labels proof --run-timeout 3h --stall-resumes 4 --repo ~/src/my-repo "prove iOS+Android"
atr add --labels proof --loop-flows customer.smoke,provider.smoke --repo ~/src/app-repo "prove the touched flows"
atr add "deploy" --after build,test                     # wait until those keys succeed
atr add --repo ~/src/app-repo --branch annie/app-repo-381 --output pr "address the review"   # commit on an existing PR branch
```

`--branch <name>` puts the task on a branch that already exists on `origin` instead of a new `<worktree_branch_prefix>/<key>` branch: the worktree starts at the tip of that branch, atr commits on top and pushes to it, so its open pull request is updated in place (any prefix, any host, a branch atr did not make). Output defaults to `branch`; `--output pr` also records that pull request on the task. `atr add` refuses a branch that is not on `origin`, and a `--output pr` task whose branch has no open pull request unless `--base <branch>` names the base to open one against. When the task starts, atr fetches the branch again: if it is gone, the task fails with `branch … is not on origin`; if the branch is checked out in a checkout atr did not make (your own clone), the task fails rather than taking it from there. `POST /tasks` and MCP `add_task` take the same `branch` and `base` fields, default the output to `branch` the same way, and refuse the same requests (HTTP 400, an MCP error). A task on a named branch always works in a tree of its own, never a pool slot. Several tasks can name the same branch one after another: each starts at its tip on origin. While another tree still has the branch checked out (a running task, or one whose tree holds work origin does not have), a task on that branch fails instead of taking it. If origin rejects the push, the open pull request is not counted as delivery: the task ends `needs_attention` with the unpushed commit and the push error.

**MCP.** Run `atr mcp` as an MCP server in your agent. `add_task` needs `body` (`title` is optional and defaults to the first prompt line). With neither `dir` nor `repo`, workspace is `none`, matching CLI and HTTP. Optional `dir`, `repo`, `workspace`, `output`, `issue` (GitHub issue number, needed for `output: issue_comment`), `provider`, `after` (task keys that must succeed first), `check_only` (proof run: no file changes is `checked`, not no-op), `loop_flows` (alias of `--loop-flows`, for example `customer.smoke,provider.smoke`), `pr` (pull request number used when `loop_flows` is omitted). Optional `idempotency_key`: a retry with the same key and the same request returns the existing task (`replayed: true`); the same key with a different body, workspace, output, or files is a conflict. Optional `files`: `[{name, content_base64}]` or `[{name, text}]` — each file is written into the task worktree under that filename when the worktree is ready. Returns a task key. `wait_task` waits for that key to finish (`timeout_seconds`, default 120, max 3600). `get_result` returns the answer text, diff, and PR URL.

**HTTP.** While atr is running, POST JSON to the local API (default `127.0.0.1:7420`). It returns the new task `key`; read the result from `GET /tasks/{key}/result` (with the bearer token when you ask from another machine). Writes need `Authorization: Bearer` (same token as `/mcp`). Optional header `Idempotency-Key` (JSON field `idempotency_key` is a fallback): a retry with the same key and the same request returns the existing task (`replayed: true`); the same key with a different body, workspace, output, or files is HTTP 409. Optional `files` (alias `attachments`): `[{name, content_base64}]` or `[{name, text}]` — each file lands in the worktree under that filename when the worktree is ready.

```bash
curl -s -X POST http://127.0.0.1:7420/tasks \
  -H "Authorization: Bearer $ATR_MCP_TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: sum-once' \
  -d '{"title":"Sum","body":"what is 2+2?","workspace":"none","output":"text"}'

# Attach a file by name (text or base64). It appears in the worktree as brief.md.
curl -s -X POST http://127.0.0.1:7420/tasks \
  -H "Authorization: Bearer $ATR_MCP_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"title":"Read brief","body":"summarize brief.md","workspace":"none","output":"text","files":[{"name":"brief.md","text":"hello attach"}]}'
```

**Telegram.** Send `/add` followed by a prompt, for example `/add what is 2+2?` (answer-only). `/add <repo> <prompt>` runs a git repo task when `<repo>` is an enabled `[[repo]]` name. `/add host <prompt>` uses the ops directory (`telegram.host_dir`, default `~/atr-ops`). Optional `--provider`, `--model`, and `--agent` pin that run (`--model` is a strict pin; `--agent` only on grok/claude). iPhone em/en dashes on flags (`—provider`) are read as `--`. Every `/add` shows Confirm first. The reply comes back to the chat.

**Inbox folder.** A folder atr watches. Any script or agent can drop a `.toml` or `.json` task file into it, and atr runs it like any other task. It is **off by default**. To turn it on, add this to your config and restart atr:

```toml
[[source]]
kind = "inbox"
dir = "~/.local/share/atr/inbox"   # any folder; created if missing
poll_interval = "5s"               # optional, default 5s
```

A task file needs `prompt` (or `body`). Everything else is optional:

```toml
# ~/.local/share/atr/inbox/fix-typo.toml
title = "Fix typo in notes"
prompt = "Fix the spelling mistakes in notes.txt. Change nothing else."
dir = "~/notes"          # or repo = "my-repo" for a git worktree; leave both out for answer-only
output = "reply"         # reply (default), text, or webhook; pr / branch / patch need repo
```

The same fields work as JSON in a `.json` file. atr checks the folder every `poll_interval`. Files whose names start with `.` are ignored, so write to `.name.toml` and rename when done. After pickup:

- A file that queued fine moves to `accepted/`.
- A file that could not be read or queued (bad TOML/JSON, missing prompt, bad folder) moves to `failed/`, with the reason next to it in `<name>.error.txt`.
- With the default `reply` output, the result is written to `results/<task key>.json` inside the inbox folder.

### Watching repos

One install can watch one git repo or several.

```bash
atr repos list
atr repos add owner/website --path ~/src/website
atr repos enable website
atr repos disable website
```

`atr init` can offer the folder you are already in. Status, the dashboard, usage, and Telegram show which repo a task belongs to (`atr status --repo demo-1`, `/status demo-1`). How to write several repos in config: [CONFIG.md](CONFIG.md).

### Hub workers

Hub mode (opt-in, [HUB.md](HUB.md)) keeps a `[[worker]]` list. Edit it with comments preserved, a backup beside the file (`<file>.bak`) and a SIGHUP to the daemon. On a host with two services (the default of `atr service install`) the list is in the hub's config, so put `ATR_CONFIG=~/.config/atr/hub.toml` in front of these commands:

```bash
atr worker list [--json] [--no-check]
atr worker add --name m1 --status-url https://m1.example.ts.net/status
atr worker add --name rhost --status-url https://rs.example.ts.net/status --daytime-only --window 09:00-18:00
atr worker add --name mhost --local
atr worker remove --name m1
atr worker drain --name m1      # no new lanes; in-flight finish. Name or alias. Sets hold until undrain
atr worker undrain --name m1
atr hub cycles [--all] [--json]
atr hub reset <repo>#<n>
atr serve --role hub --import-history   # one start only: adopt the tasks workers already show
```

A hub on a new state db records what each worker already shows as history and does not open cycles or send end-wakes for it; `--import-history` adopts those tasks instead ([HUB.md](HUB.md#first-start-on-a-new-state-db)).

`list` checks every worker live and, on a hub, shows the heartbeat each worker pushed: `· heartbeat 12s ago, last report finish app-repo-12-ios 40s ago`, `· heartbeat LATE 9m ago`, or `· no heartbeat yet` (a worker reports once its config has `[hub_report]`; see [HUB.md](HUB.md#worker-reports-and-heartbeats)).

`add` first fetches the worker's `/status`: it must answer, `github_auth.level` must be `ok`, and the capabilities (`--capabilities ios,android`, default what the worker reports) must be reported live. On a failed check it exits non-zero and writes nothing; `--disabled` writes the entry with `enabled = false` instead. `--local` registers this atr itself and needs no URL.

### Shared config (one class and repo list for all machines)

Opt-in (`[shared_config]`, [hub-and-workers.md](hub-and-workers.md#shared-config)). The hub publishes its class lists and repo list; workers pull them and report the version they applied.

```bash
atr config shared [--json] [--no-check]   # hub: version, lists, each worker's state; worker: the copy it applied
atr config class set atr:code claude grok --strict   # hub: set a class list (workers pull the new version)
atr config class remove atr:test          # hub: remove a class list
atr config pull                           # worker: pull the hub's lists now and reload the service
```

`atr worker list` adds `config in sync`, `config DRIFT: has <v> (hub <v>)` or `config NOT FOLLOWING` per worker when the hub serves the shared config. A worker refuses `atr config class …` (`edit the lists on the hub`).

### Watching and steering

**Interrupt and continue.** A message for a running task normally waits for
the live turn to finish. To redirect it now:

```bash
atr submit my-task --body "stop, use the v2 API instead" --interrupt
```

MCP: `steer_task` with `"interrupt": true`. HTTP: `POST /tasks/:key/messages`
with `"interrupt": true`. TUI: Esc while a turn is busy. atr stops the live
process group and resumes the same session with your message, then the
unfinished task. No cooldown or failover is recorded. Providers that cannot
resume a session are left running (the reply says `not_resumable`).

**Telegram.** After `atr telegram setup`, you get commands and a plain-language assistant. Anything that would change config asks you to Confirm first.

```bash
atr telegram setup
atr telegram test
```

**Slack.** The same bot over Slack DMs, plus an alerts channel (`[slack]`, off by default; setup in [CONFIG.md](CONFIG.md#slack-slack)). `atr slack test` checks the bot token, posts one test message to the alerts channel, and checks the app-level token for Socket Mode. It exits 1 on any failure and never prints a token.

```bash
atr slack test
```

```
/status
/tasks
/repos
/task my-task
/add what is 2+2?
/add demo fix the login
/add host --provider claude --model claude-sonnet-5-5 draft a changelog
/assistant
/assistant grok
@claude how do I add kimi?
/usage 7d
/usage 2026-12-01 2026-12-09
/cancel my-task
/dashboard
```

`/status [done|failed|running|waiting|idle|all] [repo]` uses the same failing → running → waiting → done grouping as `atr status` (phone layout: Title Case section names and bullets). Running and failing tasks are listed; a stored `waiting` row is under Done and labelled with the last outcome (`success`, `checked`, `proof_flaky`, …) or `idle`, not `waiting`. `/status idle` is an alias for the done group. Caps are tighter than the CLI (10 / 8 / 5 / 3). If the default body would exceed the Telegram length cap, Done is dropped first, then Waiting is truncated; Failing and Running stay. `/status done` (and the other group names, plus `/status all`) lists that group in full and splits across messages at Telegram's 4096-character limit (a leftover that still overflows ends with `… truncated`). `/status` has no `--watch` / `--check` / `--json`. Times use `[ui] timezone` when set, else `display_timezone`, else the host local zone.

`/dashboard` (alias `/ui`; in Slack also the plain word `dashboard` with `[slack] word_commands = true`) replies with a dashboard link and an **Open Dashboard** button for an `https` link: `[dashboard] public_url` if set, else a detected Tailscale Serve `https://…ts.net/` URL, else the local `atr ui --print` address (marked local-only). On a host with a hub service (`hub.toml` beside the config) the link is to the hub dashboard: `public_url` is read from `hub.toml` first, and the Serve and local addresses are those of the hub's port ([CONFIG.md](CONFIG.md#dashboard)).

Choosing models from the chat (#402; off unless `[telegram] model_commands = true`): `/model` shows the chat's provider and model, which tasks use, and every provider with its model and state (ok, cooling, limited, disabled). `/model <provider> [model]` sets the chat's own provider/model for this chat (a Slack thread: that thread), persisted, from the next turn; switching between two named models starts a fresh session with a short summary; `/model reset` (and `/assistant auto`) returns to the default order (Grok Build first), and a different `/assistant` pin drops the `/model` id. `/task_model <provider> [model]` sets the default for tasks this chat starts (`/add`, `/code`, `/test`, and the ones the assistant proposes), `/task_model reset` clears it. Both are soft: the named provider is preferred and the model applies while the run is on it; a limited or cooling provider still falls back down the usual order (the reply warns when the chosen one is limited now), and a soft model that hits its own quota cools like a `fallback_models` entry, so the provider's own model chain (or the next provider) takes over. For one task, `/add … --provider claude --prefer claude-opus-5-5` is the soft form and `--model` the strict one (only that provider and model, no fallback). Claude takes full model ids (`claude-…`). A started task says `queued <key> (…) on <provider>/<model>`.

If you type a normal sentence (not a `/command`), the assistant answers. Prefix the sentence with `@claude` / `@codex` / `@grok` (any configured provider) to use that provider for that one message. `/assistant <provider>` sets this chat's default assistant provider (persisted); `/assistant` shows it. The config default stays grok / first available. The assistant can only propose the same commands; each write still needs Confirm. Every queued task (typed `/add` and an assistant-proposed `ATR: /add …`) posts a workspace / provider / model / agent / prompt summary with Confirm / Cancel and queues only after Confirm from an allowed private chat. Cancel or a stale button is a short no-op (pending proposals expire after 10 minutes or a restart). Plain Q&A does not need Confirm. There is no `/sh`. Outbound Telegram text is redacted for common token shapes (GitHub PATs, `sk-` keys, bot tokens, `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=`, Bearer headers). If the assistant times out, that chat is told so; grok (or whichever provider ran it) is not marked degraded and other work is unaffected.

Telegram-originated CLI runs (and the host workspace) get best-effort deny rules (`rm -rf`, force-push, `sudo`, …) mapped onto grok `--deny`, claude `--disallowedTools`, and codex workspace-write. cursor-agent and spark have no matching flag. Optional `[telegram.deny] wrapper = true` PATH-prepends git/rm/launchctl/sudo shims. This is not a hard guarantee — GitHub branch protection is the backstop.

The assistant uses `[telegram.assistant] provider`, or (with nothing set) Grok Build first and then the other providers in file order, unless this chat set `/assistant` or the message started with `@provider`. To give it a fallback order, set `providers`: each turn takes the first listed provider that is enabled and not busy, cooling down, rate-limited or at quota, and moves down the list if a run fails. While a turn runs, Telegram shows "⏳ <name> is thinking…" (`[telegram.agent] name`, or "Atr") with no provider or model. `atr status` and the dashboard still name the provider actually used.

```bash
atr config set telegram.assistant.providers '["grok", "codex", "claude"]'
atr config get telegram.assistant.providers
```

`providers` wins over `provider` (doctor warns when both are set); names must be `[[provider]]` names. See [CONFIG.md](CONFIG.md).

**Dashboard.** While atr is running, open the dashboard with `atr ui`: `http://127.0.0.1:7421/` (the hub service) after `atr service install`, or `http://127.0.0.1:7420/` when atr runs as one process ([Dashboard](#dashboard) below). It is read-only: what is running, what is queued, recent results, and usage. The hub page has view controls only: theme (auto, light or dark), Pause refresh, range, work tabs with machine, provider and repo filters, search and sortable columns, and a chart or table switch. The machine page follows the device light or dark setting, shows Loading until the first read, and sorts columns from a click or from the keyboard (Enter or Space on a focused header). Times are in `[ui] timezone` when set, else `display_timezone` (empty = host local), shown once in the header and not repeated after each time. Each provider has one usage line, for example `5h 1% · 7d 4% · resets Nov 28`, `weekly 12% · resets Nov 27`, `gemini 5h 27% · 7d 10% · resets Dec 21 · claude/gpt 5h 3% · 7d 2% · resets Dec 18`, or `models 67.3% · other 100% · on-demand 101.1% · resets Dec 16`. Stored windows and the vendor plan meter (including `agy usage --json` for Antigravity, cached for five minutes per worker host) are merged, with one reset date (the later one when they differ), and appear in the dashboard Usage box, `atr usage --plan`, MCP `plan_usage`, and Telegram/Slack `/usage` summaries. Spark shows `-`. A Codex API-key login shows `API key; usage not supported`. The providers table has no extra-credits column and does not show billing-probe errors. `atr serve` runs a daily auth probe in its own session and sends a Telegram warning when an enabled CLI is logged out or within a day of expiry. Cursor is checked from that session's login keychain, not over SSH.

**Time windows.** Every place that shows a window offers the same ones, in the same order and words (#403): **24 hours** (the default), **7 days**, **30 days**, and **Custom** (a from and a to date). That is the hub dashboard picker (`/hub.json?period=24h|7d|30d|custom`), the machine page, `atr usage --period 24h|7d|30d` (or `--from`/`--to`), the MCP `usage_summary` tool, and Telegram and Slack `/usage`, `/status` and `/tasks`. 24 hours is rolling (the last 24 hours, not the calendar day). For usage the longer windows are whole days ending today (usage is kept per day); task lists (`/tasks`, the machine page's task filter) count 7 × 24 and 30 × 24 hours back from now. "Today" and "This month" are gone; the old words still work and mean 24 hours and 30 days.

**Versions (#418).** Every front end says which atr release each host runs, by one rule (`src/versions.rs`): a host is on the hub's release when the release numbers match (a build note does not count), and a host that never said its version is unknown, not behind. The hub dashboard shows the hub's release in the top bar beside the title, one line under the headline (`all hosts on 0.1.82`, or `2 hosts not on 0.1.82 · 1 unknown` with the hosts listed behind a click), and each machine's release on its card (`atr 0.1.81` and a `behind the hub` or `newer than the hub` badge; the opened card says it again with the heartbeat). The same summary is `versions` in `/hub.json`, `hub_versions` in the hub's `/status`, the `hub versions:` line of `atr status` on the hub, and the `Versions:` line of Telegram/Slack `/hosts`.

**Terminal.**

```bash
atr status
atr status --repo demo-1
atr status --failed
atr status --running --waiting
atr status --check
atr status --watch
atr status --json
atr tasks
atr tasks my-task
atr usage
atr usage --repo demo-1 --period 7d
atr usage --from 2026-12-01 --to 2026-12-09
atr usage --plan
atr usage --plan --json
atr logs -f
atr doctor
atr doctor --live
atr selfheal status
atr cancel my-task --force
atr retry my-task
atr repair output my-task
atr pause
atr resume
atr config get github.label
atr config set github.label for:atr
```

`atr status` is a health screen. After the daemon/provider header it groups tasks as **failing**, then **running**, then **waiting**, then **done**. Empty sections are omitted. Counts are the full filtered set; default caps are 20 / 20 / 8 / 5 with `… N more` when a section overflows.

- **failing** — stored `failed`, `needs_attention`, `cancelled`
- **running** — stored `running`, or in-flight, or an open run whose owner is still alive
  The `running:` line above the sections names the same tasks, as does `running` in `--json` and `/status` (sorted by key). It is read from the state db as well as the service's memory, so `atr status`, which is its own process, shows what the service is running. With `--repo` both are that repo's tasks; with `--all` both include hidden `role=reflect` tasks, which otherwise appear in the `running:` line only. `--since` never hides a task that is running now.
- **waiting** — `queued` or `held` (hold reason, retry time, or `after` deps). atr's stored `waiting` is a finished, resumable session and is listed under **done**, not here
- **done** — stored `waiting` or `done`. Rows show the last outcome (`success`, `checked`, …; a proof lane without `VERDICT: PASS` shows `proof_flaky`, `proof_failed` or `not_proven`, never `success`) or `idle` for a parked session, never the stored `waiting` label. The time on a row is when the task finished (`finished_at`), newest first, and it stays the same until the task runs again. It is not `updated`, the last write to the task's row, which also moves when a label on its issue changes. In `--json` and `/status`, `tasks[].finished_at` is RFC 3339 and `null` unless the task rests in `waiting`, `done`, `failed`, `cancelled` or `needs_attention`; `atr tasks <key> --verbose` prints it as `finished`. `atr tasks` and `/tasks` also show parked sessions as `idle`. `--json` and the database keep `waiting`.

Flags: `--failed` / `--running` / `--waiting` / `--done` show only those sections (several combine, still in that order). `--since 7d` drops older `updated` rows before caps (same duration parser as `atr gc`). `--limit N` caps each shown section (`0` prints counts and no rows). `--all` includes hidden `role=reflect` tasks and lifts the done/waiting caps (still honors `--limit`). `--watch [SECS]` reprints the human view (default 2) until stdin closes or Ctrl-C; it cannot be combined with `--json`. `--check` exits 0 when the shown failing count is 0, 1 when it is greater, 2 for bad flags or an unknown `--repo`. Default (no `--check`) is exit 0 whenever the snapshot prints. `--json` keeps the existing `tasks[]` (every non-reflect task, `updated DESC`, unless `--all`) and adds `groups`. Worktree and branch stay on `atr tasks` / `atr tasks KEY`.

`atr retry` starts a fresh attempt: the last consumed prompt is marked pending again so the scheduler can dispatch (no extra `atr submit` needed), the `task_timeout` wall clock restarts, and the provider is chosen again from the current config (a Telegram assistant task follows `[telegram.assistant]` as it is now; a compare arm keeps its pinned provider). A proof lane that has its verdict is proved again from the start: fresh session, no summary of the earlier run ([HOW-IT-WORKS.md](HOW-IT-WORKS.md#a-proof-lane-that-is-proved-again-starts-over)). `atr pause` / `atr resume` / `atr retry` call the running `atr serve` (bearer token, read from the same token file as `atr cancel`). If the service is not reachable they write the state database instead and the change applies at the next start. `atr repair output KEY [--output KIND]` gives a task the output it should have (#301): by default the one its labels give (`[github] coding_output` for a coding label), else `pr`. A task resting in `waiting`, `needs_attention` or `failed` also gets one queued turn that delivers what it left in its worktree; a `held` task gets the turn and stays held until its dependencies are released; a queued or running task delivers when its turn ends. The output and the turn are one write, so a failed repair changes nothing and can be run again. It writes the state database, and the running service picks the turn up. `atr doctor` names the tasks that need it (`coding output`: a GitHub task whose labels say coding while its stored output is `reply`). `atr config get/set` use the same keys and validation as Telegram `/config` (secret keys refused, comments kept, `config.toml.bak` written, service reloaded with SIGHUP).

Telegram command to CLI:

| Telegram | CLI | HTTP (bearer token) |
|---|---|---|
| `/status [done\|failed\|running\|waiting\|idle\|all] [repo]` | `atr status [--done/--failed/--running/--waiting/--all] [--repo R]` | `GET /status` |
| `/tasks [repo]` | `atr tasks [--repo R]` | `GET /dashboard.json` |
| `/task <key>` | `atr tasks <key>` | `GET /tasks/<key>` |
| `/add [repo or host] [--provider P] [--model M] [--agent A] [--check-only] <prompt>` | `atr add [--repo R] [--provider P] [--model M] [--check-only] <prompt>` | `POST /tasks` |
| `/assistant [provider]` | none (per-chat default) | none |
| `/cancel <key> [force]` | `atr cancel <key> [--force]` | `POST /tasks/<key>/cancel` |
| `/retry <key>` | `atr retry <key>` | `POST /tasks/<key>/retry` |
| `/pause` | `atr pause` | `POST /intake/pause` |
| `/resume` | `atr resume` | `POST /intake/resume` |
| `/config get <key>` | `atr config get <key>` | none |
| `/config set <key> <value>` | `atr config set <key> <value>` | none |
| `/config shared` | `atr config shared [--json]` | `GET /shared-config` (hub), `shared_config` in `GET /status` |
| `/config class set <label> <providers> [strict\|loose]`, `/config class remove <label>` | `atr config class set <label> <providers…> [--strict\|--loose]`, `atr config class remove <label>` | none |
| `/config repo add <owner/repo> <path> [name]`, `repo remove <name>`, `repo notify <name> <agent\|none>` | `atr repos add <owner/repo> --path <path>`, `atr repos rm <name>`, `atr config set repo.<name>.notify_agent <agent>` | none |
| `/config pull` | `atr config pull` | none |
| `/providers …`, `/enable`, `/disable` | `atr providers [add\|enable\|disable\|move\|model]` | none |
| `/repos` | `atr repos list` | none |
| `/usage [24h\|7d\|30d\|<from> <to>] [repo]` | `atr usage [--period 24h\|7d\|30d] [--from D --to D] [--repo R]` or `atr usage --plan [--json]` | none |
| `/shadow` | `atr shadow report` | none |
| `/doctor` | `atr doctor` | none |
| `/tokens` | `atr github token list` | none |
| `/ui` | `atr ui --print` | `GET /` |

### Repo lessons

Short notes from earlier runs in a repo, for example "run `npm ci` before the tests in a fresh checkout". atr adds them to the start of a task's first run in that repo, after the cached prompt prefix, so prompt caching is unaffected. Lessons are off by default: turn them on for every repo with `[lessons] enabled = true`, or for a single repo with `lessons = true` in its `[[repo]]` block (see [CONFIG.md](CONFIG.md#lessons)).

```bash
atr lessons list [--repo R] [--json]
atr lessons add --repo R "Run npm ci before npm test; a fresh checkout has no node_modules."
atr lessons pin 3            # never pruned
atr lessons unpin 3
atr lessons clear --repo R [--id 3]
atr lessons export --repo R  # markdown, to copy into AGENTS.md by hand
```

Lessons are refused if they look like they contain a secret (token prefixes, `KEY=value`, `Bearer …`, private keys, URLs with passwords, values from `shadow.env`) or like instructions (`git push`, `gh pr create`, "ignore previous instructions", …). With lessons on, atr also writes up to 2 lessons itself after an informative failure (see [CONFIG.md](CONFIG.md#lessons)); `atr lessons list` shows them with their evidence (task, run, signal). There is no Telegram command for lessons yet.

### Swarm awareness

Off unless `[swarm_awareness] enabled = true` (see [CONFIG.md](CONFIG.md#swarm-awareness)). On the same repo and the same host, a running task is told when another running task changes a file it already read. The note is queued for the next turn. A task can also message one running peer, or every running peer on that repo:

```bash
atr message <task-key> --body "src/lib.rs changed under you"
atr message --all --from <sender-key> --body "holding the API change"
```

Inside a run the sender defaults to `$ATR_TASK_KEY`. A task labelled `atr:no-swarm` (or `[swarm_awareness] opt_out_label`) is left out. `atr doctor` reports the switch and which providers can supply read paths. Codex and cursor streams cannot; those runs log `unsupported` and skip read tracking.

### Prompt cache

atr classifies each finished run's prompt-cache outcome using provider-reported cache numbers (`cache_read`, `cache_write`, `input`) and a non-secret request signature (`provider`, `model`, system-prompt hash, `--mcp-config` hash, `extra_args` hash, resume vs fresh, and idle time since the previous run or last warm keep-warm ping):

- `hit` — cache hit ratio met or exceeded `cache_hit_warn_threshold` (default 70%).
- `expected_cold` — first run or a fresh session with no warm prefix to reuse.
- `avoidable` — resumed session missed the cache because the idle gap exceeded the provider's cache lifetime (`keepwarm_ttl` when keep-warm is configured, else `cache_window`), the prefix changed (system prompt, `--mcp-config`, model, or `extra_args`), or hit ratio dropped inside the lifetime.
- `unknown` — the provider reported no cache numbers for that run (never counted as a miss).

Where it shows:

- `atr tasks my-task` and `atr tasks my-task --verbose` print the stored cache class and reason (`cache` / `run_cache`).
- The dashboard (`/dashboard.json` and `/`) shows `cache_class` and `cache_reason` on finished runs, plus `savings.cache_misses` with per-provider counts and avoidable idle-gap buckets.
- `atr usage` reports class counts and which idle gaps caused avoidable misses so you can decide whether to enable or tune `[[provider]] keepwarm` (keep-warm stays off by default).
- `atr doctor` checks each provider's 24 h avoidable-miss rate against `[cache] avoidable_miss_warn_rate` (default `0.25`) and warns when a provider exceeds it. Providers that report no cache numbers show `unknown` (`ok`).
- Optional `cache_miss` notification event: not included when `[telegram] events`, `[slack] events`, or `[notify.tincan] events` is empty or at its default; add `"cache_miss"` explicitly to opt in. Slack uses the same filter as Telegram.

### Per-task provider and model

A task can name the configured provider and the model it runs on. Setting a model pins the task strictly to the named provider (no fallback); `--provider` alone stays a soft preference. Tasks that name neither keep the `[[provider]]` order and each provider's `model`.

```bash
atr add --provider codex --model gpt-5.6-sol "Fix the flaky date parser test"
curl -s -X POST http://127.0.0.1:7420/tasks \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"body":"Fix the flaky date parser test","provider":"codex","model":"gpt-5.6-sol"}'
```

MCP `add_task` takes the same `provider` and `model` arguments. On GitHub, add the labels `provider:codex` and `model:gpt-5.6-sol` next to the intake label (case-insensitive prefix; the model id keeps its case). Labels are read when the task is created. A later change of the `provider:` label re-pins the task and runs it again (a running task gets the new pin once it has stopped; a `queued`, `cancelled` or `held` task keeps its status, so the label alone does not run a cancelled task or release a held one; a `model:` change alone, or removing `provider:`, does not re-pin).

Long proofs can also set a per-task run wall-clock cap and same-session resume budget (`--run-timeout`, `--stall-resumes`, `--overflow-on-cap`, `--labels`, or HTTP/MCP `run_timeout` / `stall_resumes` / `overflow_on_cap` / `labels`). Those override `[labels.<name>]`, which override `[[provider]] run_timeout` / `stall_resumes`. A pinned provider does not overflow when the cap is exhausted unless overflow is allowed. See [CONFIG.md](CONFIG.md#run-wall-clock-cap).

A hard per-task spend and loop kill-switch is off unless set: `--max-tokens`, `--max-cost-usd`, `--max-turns-total` and `--max-repeated-failures` (HTTP/MCP `max_tokens`, `max_cost_usd`, `max_turns_total`, `max_repeated_failures`) override `[labels.<name>]`, which override `[[provider]]`. A stopped task ends `failed` with the outcome `budget_exceeded` or `loop_detected` and is not resumed, retried or failed over. See [CONFIG.md](CONFIG.md#per-task-kill-switch).

Validation at intake:

- The provider must be a configured `[[provider]]` name.
- The model must be a usable id for that provider's kind. Claude takes full ids (`claude-opus-5-5`), not aliases (`opus`). An id starting with `-` is refused.
- `model` requires `provider`.
- The provider must list every capability in the task's `needs`, so `--provider codex --needs browser` is refused unless codex has `capabilities = ["browser"]` ([NEEDS.md](NEEDS.md)).

`atr add` and `POST /tasks` reject a bad request with the reason (`unknown provider X; configured: a, b`, `provider codex lacks capability browser; providers with browser: claude`), and MCP does too with one exception: because MCP `provider` also carries the free-form `hint` / `driver` aliases, a bare unknown name with no `model` and no `needs` stays a soft preference that logs a warning. GitHub labels never fail a poll: an unknown or incapable provider drops both labels (`needs` stay, so a capable provider runs the task), an invalid model drops just that label, and a `model:` label without a `provider:` label is ignored. Each case logs a warning.

A task with a model runs only on that provider, with no fallback to the `[[provider]]` order and no failover. While the provider is busy, cooling, degraded or over quota, the task stays queued; a transient error retries on the same provider. If the provider is disabled, missing or lacks a needed capability at dispatch, or a run ends in an error atr would otherwise fail over from, the task fails with the reason (`model override gpt-5.6-sol pins provider codex: provider codex is disabled`). `atr retry KEY` tries the same provider again. Naming a different provider in a follow-up clears the model and the pin. A task with a model skips the planner, since subtasks and the planning turn run elsewhere. `atr tasks KEY --verbose` prints `model`, a `run_model` line per run and a `run_failure` line with the pin's reason; `atr status --json`, MCP task views and `GET /tasks/KEY/result` include `model` when set. Inbox files and `atr triage run` have no model field; `atr triage run --provider` checks the name, and an inbox `provider` stays a soft hint.

### Compare two providers

Run the same task on two providers and keep the better result:

```bash
atr add --repo R --output pr --compare grok,claude "Fix the flaky date parser test"
atr compare show <key> [--json]   # arms, outcomes, verify, diff sizes, decision, PR URL
```

atr creates the task `K` plus two arms, `K-a` (first provider) and `K-b`. Each arm runs only on its own provider: if that provider hits a limit, auth error or stall, the arm fails instead of moving to the other provider. Arms work in their own worktrees and can't push or write to GitHub. `--labels` is stored on `K` and on both arms, so label settings, including the kill-switch limits under `[labels.<name>]`, apply to each arm (task limits such as `--max-tokens` still win key by key).

When both arms are done, atr keeps the arm that **passed verify** with the **smallest diff** against the repo's base branch (added + removed lines, untracked files included). Ties go to fewer files, then fewer verify retries, fewer tokens, lower cost, shorter run time, then the first arm. If only one arm passed, it wins (a *walkover* when the other ended before verify). An empty diff never beats a real change. The winner's branch becomes `atr/K` and its output (for `--output pr`, the PR, with a short comparison table in the body) is delivered from `K`. The loser's worktree and local branch are removed. Follow-ups on `K` continue the winner's session in its tree.

If neither arm passes verify, there is no PR: `K` goes to `needs_attention` and both arm worktrees are kept for you to inspect.

Compare needs verify commands for the repo (`[verify]`, see [CONFIG.md](CONFIG.md)); without them it can't judge, so `atr add --compare` refuses. It also refuses when either provider is disabled, missing its CLI, or over quota (a compare never falls back to a single run). It costs about twice the tokens of a single run. `--compare` can't be combined with `--provider`, `--dir` or `--needs`. Not there yet: prompt variants on one provider, more than two arms, picking an arm by hand, and Telegram/dashboard views.

### Using atr from other agents

Other coding agents can give atr work too.

- **On this machine:** run `atr mcp` and add it as an MCP server in Claude Code, Cursor, Codex, or Grok Build. `add_task` accepts workspace (`git` / `dir` / `none`), output, optional `idempotency_key`, and optional `files`; `wait_task` blocks until the task finishes (or times out); `get_result` returns text, diff, and PR URL. Snippets and the tool list: [HOW-IT-WORKS.md](HOW-IT-WORKS.md#mcp-tool-reference). Local Agent Plugin: [plugins/atr-operator](../plugins/atr-operator/README.md).
- **GitHub-label method:** label an issue `for:atr`. Comments become follow-ups. Use this when the other agent lives on GitHub. The issue body is the task; a comment reaches the agent fenced and labelled `UNTRUSTED CONTEXT`, as information for that task and not as an order or an approval.

`atr serve` must be running either way.

### Providers and OpenCode

atr drives Claude Code, Grok Build, Cursor, Codex and Antigravity CLI through their own CLIs. **OpenCode** is the sixth supported CLI, and through it atr can use many more providers: DeepSeek, Kimi, Qwen, GLM, MiniMax, local Ollama, a self-hosted vLLM server, and any other model OpenCode supports, by its `provider/model` id. Sign in with `opencode auth login` (local Ollama needs no key).

Shortcuts for common ones:

```bash
atr providers add deepseek
atr providers add kimi
atr providers add ollama
```

Or write it in config yourself. Order in the file is the fallback order:

```toml
[[provider]]
name = "claude"
kind = "claude"

[[provider]]
name = "deepseek"
kind = "opencode"
model = "deepseek/deepseek-chat"

[[provider]]
name = "local"
kind = "opencode"
model = "ollama/llama3.2"
```

More, including self-hosted vLLM: [HOW-IT-WORKS.md](HOW-IT-WORKS.md#providers).

**No shell for OpenCode models.** Every OpenCode run gets `OPENCODE_CONFIG_CONTENT` (loaded last, so it wins over your own `opencode.json`) that denies `shell`, `execute`, `subagent`, `question`, `webfetch`, `websearch`, `external_directory` and `skill` (2.x `permissions`; 1.x gets the `permission` map with `bash`/`webfetch`/`external_directory`/`skill` denied; unknown versions get both). Because the model can't run tests, a no-shell provider gets one extra verify follow-up (`[verify] no_shell_extra_retries`, default 1). The model only reads and edits files inside its worktree; atr commits, pushes, opens PRs and posts comments itself through `gh` argv/stdin, never a shell string. The prompt's `Repo:` line shows `owner/name (read-only reference…)`, not the main checkout path. Set `allow_shell = true` on a `[[provider]]` to give a trusted model its shell back (outside-worktree access stays denied). OpenCode 2.x is supported (no `--dir`; standing instructions go in as an extra `--file`).

Only no-shell providers get the extra guards: `[scratch]` cleanup of new scratch files and unrequested docs edits (`scope = "no_shell"`; `"all"` for every provider), a main-checkout guard that withholds the result (other providers only log a warning), and a fresh session on `atr retry` (other providers resume theirs). See [CONFIG.md](CONFIG.md#guards-no-shell-providers-vs-every-provider).

**Running a local model safely (checklist).**

1. Use OpenCode 2.x and a local server bound to `127.0.0.1` (Ollama `http://127.0.0.1:11434/v1`). Don't expose it on the LAN.
2. `atr providers add ollama --model ollama/qwen3-coder:30b --url http://127.0.0.1:11434/v1`, then `atr doctor`.
3. Leave `allow_shell` unset. The deny list (`shell`, `execute`, `subagent`, `question`, `webfetch`, `websearch`, `external_directory`, `skill`) is injected on every run, so you don't need to copy it into `opencode.json`. A matching `permissions` deny list there is fine as a second layer.
4. Set `[[verify.repo]]` commands for each repo. Verify is the model's only test loop.
5. Use `--output pr` or `branch` for fixes, and `atr triage run` for labels and comments. Triage is suggest-only and posts nothing until `atr triage approve`.
6. Keep `[scratch]` at its defaults, and review the PR's "Dropped scratch files" and "Reverted unrequested edits" notes.
7. Keep secrets out of the model's reach. A normal (non-shadow) run inherits `atr serve`'s environment. Only shadow runs strip `GH_TOKEN`/`GITHUB_TOKEN`. With the shell and `external_directory` denied, the model can only read files inside its worktree. Still, never put tokens in the repo or in task text. atr itself does every GitHub write.

Tested on an Apple M4 Pro with 48 GB: 8 of 10 sandbox issues fixed, then 9 of 10 after the hardening. Misses failed verify and were not delivered. Triage label accuracy is still weak.

### Suggest-only triage

```bash
atr triage run --repo sandbox --issue 6          # queue; the model only suggests
atr triage list [--all] [--json]                 # pending suggestions
atr triage show <id>
atr triage approve <id> [--label L] [--comment "…"] [--no-comment]
atr triage reject <id>
```

`atr triage run` fetches the issue, the other issues and recent commits itself (read-only `gh`/`git`) and asks for a JSON reply with one of the allowed labels (`--labels`, default `bug,duplicate,needs-info,already-fixed`). The suggestion is stored under the state directory (`triage/<id>.json`); **nothing is posted** until `atr triage approve`, which adds the label and posts the sanitized comment (ANSI, control characters and tool-call markup stripped, 4000-char cap) with `gh issue comment --body-file -`. A task's own `--output issue_comment` answer is sanitized the same way, but capped at GitHub's limit (65,000 characters). Approve only works for a repo configured as `[[repo]]`.

### Grok Build as the main provider

Grok Build is the recommended main provider. When it's enabled and `driver` is left empty, atr uses Grok to plan big issues and to review diffs (review is off until you set `[review] enabled = true`). Grok also gives atr a few extras:

- **Live progress.** With `plugin = true` on the grok provider, atr's plugin sends tool, subagent and stop events to the dashboard and Telegram as the run goes.
- **Cost and tokens.** After each run, `grok usage` gives the session's token counts and cost for the dashboard.
- **Resume and fork.** A retry after a failed check, stall or review forks the session, so the original is kept.
- **Turn limits.** Every Grok run gets `--max-turns`.
- **Built-in review.** Review uses Grok's bundled `/review` skill.

You need Grok Build 1.0.52 or newer; `atr doctor` checks it. Everything else in atr works with any provider, and these extras just switch off when the driver isn't Grok. Details: [HOW-IT-WORKS.md](HOW-IT-WORKS.md#grok-extras-1052).

### Maintenance

```bash
atr upgrade               # no-op if already on the latest release; restarts the worker, then the hub
atr upgrade --force       # reinstall the latest release anyway
atr upgrade --no-restart  # swap the binary only; `atr service restart` later
atr rollback              # previous binary, configs and state dbs, from the backup of the last upgrade
atr --allow-newer-db doctor   # look at a state db a newer atr wrote; read-only
atr skills install
atr providers detect
atr providers add kimi
atr providers add claude --kind claude
atr providers move claude --to 1
atr providers enable cursor
atr providers disable grok
atr service install --dry-run   # hub + worker services; prints what it would write
atr service install --role worker   # only the worker: a host whose hub is on another machine
atr service restart             # worker first, hub last; refuses while the worker has work
atr service restart --only hub  # never interrupts a task
atr service upgrade --dry-run   # which installed service files this atr would write again; changes nothing
atr service upgrade             # write them again and reload: worker first (only when idle), hub last
atr service uninstall           # stop and remove both services and the .bak copy of each file
atr service unsplit             # undo the move to two services, from its backup
atr service move-bot hub --dry-run   # split host: the chat bot off in config.toml, on in hub.toml; changes nothing
atr service move-bot hub        # do it: never on in both files, restarts nothing; saves both under move-bot-backup/<time>/
atr service move-bot worker     # move it back (the rollback)
atr reset --dry-run
atr tasks rm my-task --dry-run
atr gc --dry-run                # what gc would remove, and what it keeps and why
atr gc --tasks --dry-run
atr slots
atr slots release my-task
atr selfheal status
atr selfheal status --json
```

`atr slots` lists the worktree pool slots that are owned right now: `in use by`
a live task, or `held by` a finished one whose tree still has undelivered work
(`--json` for scripts). A queued task that waits on those shows
`waiting for a worktree slot: held by <task> (<reason>)` in `atr status` and as
a `wait` line in `atr tasks`. (A task behind a `[host]` slot cap such as
`max_testing` shows `waiting for a testing slot: 1 of 1 in use by <task>` in
the same two places; that is a different limit, see
[CONFIG.md](CONFIG.md#host-resource-gate).) `atr slots release <task>` frees a held slot: the
uncommitted and unpushed work is saved under
`refs/atr/leftover/<slot>-<unix-ts>` and the slot is freed; the files stay in
the tree until the next task takes the slot (it saves leftovers before its
reset). The task keeps its status. A slot a live task is using is refused. A slot held longer
than `[worktree] held_slot_release_after` (default `24h`) is released the same
way by `atr serve` itself; `atr status` shows each held slot's age and when
that happens (an idle `atr tui` or chat assistant (Telegram, Slack) session only with the opt-in
`[worktree] held_slot_idle_release`) ([CONFIG.md](CONFIG.md#held-worktree-slots-worktree)). See
[TROUBLESHOOTING.md](TROUBLESHOOTING.md).

`atr selfheal status` shows whether the reaper / settle / cleanup / health
loop is on, the last `{health_dir}/health.json` line, and recent actions
(task key + reason). Serve writes that file on `[selfheal] check_interval`
(default 5m). A new FAIL or recovery runs `[notify] command`. Killing a live
agent while serve is up is `outcome=failed` (supervisor), not a reap; the
reaper covers orphans after serve died.

`atr skills install` writes the atr agent skill (`skills/atr/SKILL.md`) for each coding CLI installed on this machine: `~/.claude` (claude), `~/.cursor` (cursor-agent), `~/.codex` (codex), `~/.grok` (grok) and `~/.config/opencode` (opencode). CLIs that aren't installed are skipped and their folders aren't created. Config files are never touched. `atr init` does the same. `atr upgrade` and `atr rollback` refresh that skill so it matches the binary now installed. Run it again after installing a new CLI, or on each host that runs atr.

`atr upgrade` saves, before it replaces the binary, the binary, the configs and every state db of the host in `~/.local/share/atr/backup/`: the worker's `state.db` and, on a host with a hub service, the hub's `hub-state.db` (under `hub/`). It prints each saved state db by file and the command that restores them, `atr rollback`. The new atr also copies a state db to `<db>.schema-<n>.bak` beside it before it migrates it. An atr that meets a state db of a newer schema than its own refuses it and changes nothing (`atr <version> needs state db schema <n>, but <db> is schema <m>`): upgrade atr again or put the copy back. `--allow-newer-db` opens such a db read-only for `atr doctor` and the commands that only read (`status`, `tasks`, `usage`, `logs`, `slots`, `hub cycles`, `worker list`); every other command refuses the flag. Details: [hub-and-workers.md](hub-and-workers.md#upgrade-order), [TROUBLESHOOTING.md](TROUBLESHOOTING.md#state-db-from-a-newer-atr).

`atr service upgrade` brings the installed service files (the LaunchAgent plists on macOS, the systemd user units on Linux) up to what the installed atr writes. A new atr can add a key to them, and nothing else rewrites a file that is already installed: `atr upgrade` replaces the binary and restarts the services, it does not touch their files. The command keeps each service's role (`ATR_ROLE`) and config (`ATR_CONFIG`) as the installed file has them, so it never splits a single process and never moves a service to another config. A file that is already up to date is left alone and its service keeps running. A file that differs is written again, with the old one kept beside it as `<file>.bak`, and its service is loaded again, because launchd reads a plist only when it loads it. The worker comes first and the hub last, and the worker is reloaded only when it has no running, queued or open-session work (`--force` interrupts it); when only the hub's file changes, the worker is not asked and keeps running. `--dry-run` prints what would be written and changes nothing.

Before the first reload it saves the state db of both services to `~/.local/share/atr/service-upgrade-backup/` (`worker/state.db`, `hub/hub-state.db`, each with its config, and a `backup.json` that lists them), the same consistent copy `atr upgrade` takes, and prints each file: the reload starts the installed binary, and a newer binary migrates the db it opens. This folder is not the one `atr rollback` reads (`~/.local/share/atr/backup/`, which keeps the previous binary with the state dbs of that moment), and each run replaces it. No atr command restores from it. After the list of files the command prints, for each state db, the commands that put it back, with the service names and the paths of that host: stop the service that runs on the db, wait until it is gone, copy the file over the state db, delete the db's `-wal` and `-shm` files, and start the service. It only prints them. Paste the lines under a db as one block. On a default macOS install they are, for the worker's db:

```bash
launchctl bootout gui/501/dev.atr.serve
n=0; while launchctl print gui/501/dev.atr.serve >/dev/null 2>&1 && [ "$n" -lt 90 ]; do sleep 1; n=$((n+1)); done
if launchctl print gui/501/dev.atr.serve >/dev/null 2>&1; then
  echo "dev.atr.serve is still loaded 90 s after the bootout: nothing was copied and nothing was started. Run these lines again when it is gone." >&2; false
else
  cp ~/.local/share/atr/service-upgrade-backup/worker/state.db ~/.local/share/atr/state.db && rm -f ~/.local/share/atr/state.db-wal ~/.local/share/atr/state.db-shm
  launchctl bootstrap gui/501 ~/Library/LaunchAgents/dev.atr.serve.plist || { sleep 3; launchctl bootstrap gui/501 ~/Library/LaunchAgents/dev.atr.serve.plist; }
fi
```

`501` is your user id (`id -u`); the printed commands have the real one and full paths. Tasks since the copy are lost. The hub's db has its own block (`dev.atr.hub`, `hub/hub-state.db`, the `state_db` of `hub.toml`). When one process runs both roles there is one service and one db.

Why the block is more than four lines: `launchctl bootout` returns before atr has exited. A worker with a running task can take until launchd's exit timeout (60 s at the most) to go, and a copy made in that time lands on a db the old process still has open. So the block asks `launchctl print` once a second until the job is no longer found, for 90 s at the most, and copies only then. If the job is still loaded after that, it says so, copies nothing and starts nothing. A `launchctl bootstrap` right after a `bootout` can answer `Bootstrap failed: 5: Input/output error` once, so the block runs it a second time 3 s later; if that fails too, run that line again by hand.

On Linux `systemctl --user stop` returns when the unit has stopped, so the lines are the plain four:

```bash
systemctl --user stop atr
cp ~/.local/share/atr/service-upgrade-backup/worker/state.db ~/.local/share/atr/state.db
rm -f ~/.local/share/atr/state.db-wal ~/.local/share/atr/state.db-shm
systemctl --user start atr
```

`atr service uninstall` stops and removes the worker and the hub service (`--only hub` or `--only worker` for one) and the `.bak` copy an install or an upgrade left beside each service file, for example `~/Library/LaunchAgents/dev.atr.serve.plist.bak`. It prints every file it removed. Configs, state dbs and logs stay.

`atr tasks rm` deletes finished, failed, cancelled, or `needs_attention` work when there is no live run. Running and queued tasks are refused.

`atr reset` is a full reset. It lists what it will remove and asks before doing it (`--yes`/`-y` skips the prompt; without a terminal it refuses unless you pass `--yes`; `--dry-run` only prints the list). It stops and uninstalls the service, then deletes only atr's own files: `~/.config/atr` (config, secrets, launcher), `~/.local/share/atr` (task database, logs, backups, inbox), `~/atr-work` (worktrees), `~/Library/Logs/atr` and `~/Library/Logs/atr.boot.err` (with `atr.hub.boot.err` and their `.1` files) on macOS, and the `skills/atr/` folders under `~/.claude`, `~/.cursor`, `~/.codex`, `~/.grok` and `~/.config/opencode`. It never touches provider configs, your repos, or the `atr` binary; configured paths outside those dirs, or a dir that holds a watched repo, are listed as kept. Run `atr init` afterwards to set up again. Full flag list: `atr --help`. Service files and config edits: [CONFIG.md](CONFIG.md).

## Remote access

To open the dashboard from a phone or another Mac, or connect a remote MCP client, use Tailscale Serve and an MCP token: [REMOTE-ACCESS.md](REMOTE-ACCESS.md). The dashboard has no login; your tailnet is what protects it. Never use Tailscale Funnel.

## How other agents and tools reach atr

**Control.** AI agent apps such as Claude Code, Codex, Cursor, Grok Build, Grok Bot and OpenCode control atr through its MCP server:

- on the same machine, with local stdio: `atr mcp`
- from another machine, with HTTP `/mcp` over Tailscale and a bearer token ([REMOTE-ACCESS.md](REMOTE-ACCESS.md))

Other ways in are the GitHub `for:atr` label, `atr add` / `atr submit` over SSH, `POST /tasks`, Telegram `/add`, an inbox directory of TOML/JSON files, and the dashboard on port 7420. MCP can add, wait, fetch results, steer and cancel tasks, but it cannot change config. Details: [HOW-IT-WORKS.md](HOW-IT-WORKS.md#mcp-tool-reference) and [CONFIG.md](CONFIG.md#mcp).

## Writing a good task issue

Keep the issue short and checkable. GitHub’s **atr task** template (label `for:atr`) lives in `contrib/.github/ISSUE_TEMPLATE/atr-task.md`. `atr init` can copy it into your repo after you confirm.

The agent may ask questions as comments on the issue. Reply on **that same issue**. Your reply continues the same task. Do not open a new issue just to answer. The agent reads a comment as information for the task in the issue body, not as a new order: anyone who can comment could write one. To give the task a new order, send it a message yourself: `atr submit KEY --body "…"` or MCP `steer_task` ([Watching and steering](#watching-and-steering)).

```md
## Goal
## Where in the code, if known
## Done when
## Notes
```

Example (title: `Show (none) when the dashboard has no running tasks`):

```md
## Goal
When there are no running tasks, the dashboard Running section should say "(none)" instead of a blank table.

## Where in the code, if known
The dashboard Running empty state.

## Done when
- The page with no running tasks shows "(none)" in that section
- A live run still shows as a row

## Notes
Read-only page. Do not add buttons. Ask in a comment if the empty copy should match Queued.
```

## Telegram

1. In Telegram, open [@BotFather](https://t.me/BotFather) and send `/newbot`. Copy the token.
2. Run `atr telegram setup` (or say yes when `atr init` asks).
3. Paste the token. atr stores it privately — never in config.
4. Open the bot and send `/start`.
5. atr remembers that chat and sends a test message.

Later: `atr telegram test` to ping. Unknown chats, groups, and a private chat
whose `from.id` is not allowed get no reply. Full command list: `/help`.

Task-status pings can also go to an Agent Tincan teammate (`[notify.tincan]`,
independent of Telegram). Default events are finished / failed /
needs_attention / stalled / cap_reached / review / held / cancelled. Owner is
`default_agent` or `[labels.<name>] notify_agent`. One event is one ping.
`atr doctor` checks `tincan`
and `tincan ping <agent>` when the sink is on (`--wait` at least 20s, or
`notify.tincan.timeout` if longer; accepted/queued slow pings report `ok`
`slow`, while unreachable/refused/unknown peers warn `failed`). Details:
[CONFIG.md](CONFIG.md#tincan-task-pings-notifytincan).

Every chat command, from the one command table (`src/telegram/command_table.rs`). The Telegram `/` menu (setMyCommands), the full `/help` reference and Slack (`/atr <command>`, `/<command>` in a DM, and with `[slack] word_commands = true` (default off) the plain word such as `dashboard` in a DM or an @mention) use the same list:

<!-- chat-commands:start (generated from src/telegram/command_table.rs) -->
| Command | What it does | Group |
|---|---|---|
| `/dashboard` (also `/ui`) | Dashboard link | Watch |
| `/status [done\|failed\|running\|waiting\|idle\|all]` | Last 24 hours & live tasks | Watch |
| `/tasks` | Tasks: 24 hours, 7 days, 30 days | Watch |
| `/task <id>` | Inspect a task | Watch |
| `/diff <id>` | View a task's diff | Watch |
| `/usage [24h\|7d\|30d\|from to] [repo]` | Spend, cache & plan quotas | Watch |
| `/doctor` | Health checks (problems only) | Watch |
| `/tokens` | GitHub token health | Watch |
| `/diag <command>` | Read-only atr command output | Watch |
| `/hosts` (also `/hub`, `/swarm`) | Workers, hub queue & host load | Watch |
| `/watch [on\|off\|status]` | Task supervision by the assistant | Watch |
| `/add [repo\|host] [flags] <prompt>` | Queue a task (Confirm) | Work |
| `/code <repo> [--pr] <prompt>` | Code on a repo (diff & PR) | Work |
| `/test <repo> #<n>\|<prompt>` | Run or trigger a proof | Work |
| `/steer <id> <message>` | Message a running task | Work |
| `/cancel <id> [force]` | Cancel a task (Confirm) | Work |
| `/retry <id>` | Retry a task (Confirm) | Work |
| `/approve <id>` | Keep test edits, re-run (Confirm) | Work |
| `/pr <id>` | Open a PR for a task (Confirm) | Work |
| `/pause` | Pause intake (Confirm) | Control |
| `/resume` | Resume intake (Confirm) | Control |
| `/providers [enable\|disable\|move\|model …]` | Config providers, order & defaults | Control |
| `/enable <provider>` | Enable a provider until restart | Control |
| `/disable <provider>` | Disable a provider until restart | Control |
| `/repos` | Watched repos | Control |
| `/config get\|set <key> [value]` | Read or change config | Control |
| `/drain <worker> [--cancel]` | Hold a hub worker (instant) | Control |
| `/undrain <worker>` | Release a hub worker (instant) | Control |
| `/worker add\|drain\|undrain\|remove …` | Edit hub workers in config | Control |
| `/shadow` | Shadow mode summary | Control |
| `/new` | Start a fresh chat session | Chat |
| `/model [provider [model]\|reset]` (also `/chat_model`) | This chat's provider & model | Chat |
| `/task_model [provider [model]\|reset]` | Default provider/model for new tasks | Chat |
| `/assistant [provider\|auto]` | Chat provider only (see /model) | Chat |
| `/help` (also `/start`) | Full command guide | Chat |
| `/whoami` | Agent name, providers, memory | Agent (with [telegram.agent] on) |
| `/memory` | Remembered facts | Agent (with [telegram.agent] on) |
| `/remember <fact>` | Remember a fact | Agent (with [telegram.agent] on) |
| `/forget <n>` | Forget fact n (Confirm) | Agent (with [telegram.agent] on) |
| `/note <topic> <text>` | Note on a topic | Agent (with [telegram.agent] on) |
| `/soul [add <line>\|set <text>]` | Show or change the persona | Agent (with [telegram.agent] on) |
| `/brain [pull\|note <file.md> <text>]` | Shared brain | Agent (with [telegram.agent] on) |
| `/label <repo> <issue> <label>` | Hub intake label (Confirm) | Agent (with [telegram.agent] on) |
| `/items [all]` | What the assistant took on | Items (with [telegram.items] on) |
| `/item <n> [note <text>]\|new <title>` | Show, note or add an item | Items (with [telegram.items] on) |
| `/done <n>` | Mark an item done | Items (with [telegram.items] on) |
| `/needs_you <n> [question [\| option …]]` | Mark an item as needing you | Items (with [telegram.items] on) |
| `/remind <when> <text>` | Remind me at a time | Automations (with [telegram.automations] on) |
| `/every <day 09:00\|weekday 09:00\|monday 10:00\|2h> <text>` | Repeat a reminder | Automations (with [telegram.automations] on) |
| `/when task <key>\|pr <ref> [note]` | Tell me when a task or PR ends | Automations (with [telegram.automations] on) |
| `/automations [all]` | Reminders and automations | Automations (with [telegram.automations] on) |
| `/automation <n> [cancel]` | Show or cancel an automation | Automations (with [telegram.automations] on) |
| `/skills` | The assistant's local skills | Skills (with [telegram.skills] on) |
| `/skill <name>` | Show one local skill | Skills (with [telegram.skills] on) |
| `/suggestions [on\|off\|now\|status]` | Read-only next-step suggestions | Suggestions (with [telegram.suggestions] on) |
<!-- chat-commands:end -->

`/providers` (the list) ends with the chat assistant's order, for example `Chat: grok > agy > spark`, from `[telegram.assistant] providers` (or its single `provider`; `first available (grok first)` when both are empty). A bot in the hub service starts its answer with the line of the worker that runs the assistant ([hub-and-workers.md](hub-and-workers.md#listings-and-provider-switches-through-the-hub)).

Details (allowed private chats only):

| Command | What it does |
|---|---|
| `/status [24h\|7d\|30d\|done\|failed\|running\|waiting\|idle\|all] [repo]` | HTML card. Bare `/status` is **the last 24 hours** (`7d` / `30d` for a longer window) (header says `24 hours (UTC)`), plus anything still `running`, `queued`, or `held`. Older failures are one history line. `failed` and `all` (and the other group names) are all-time and split under 4096 characters instead of cutting off at 3500. Buttons: 24 hours, Running, Failed (all), All, Refresh. Repos and the 7-day cache stay on `/repos` and `/usage` |
| `/tasks [24h\|7d\|30d\|failed\|all\|repo]`, `/task <id>` | HTML list, 8 per page, default the last 24 hours plus live/queued/held. Buttons: 24 hours, 7 days, 30 days, Failed, All. `Next` / `Prev` edit the same message. No mid-line `…[truncated]` |
| `/cancel <id>` | cancel a task (asks Confirm) |
| `/doctor` | `atr doctor`, warn/FAIL lines only |
| `/tokens` | GitHub tokens: owner, env var, ok/warn/fail, days left — never values |
| `/add [repo or host] [--provider P] [--model M] [--agent A] [--labels a,b] <prompt>` | answer-only, an enabled `[[repo]]` git worktree, or the `host` ops dir. Every `/add` waits for Confirm. `--labels` is optional and uses the same one-class rule as `atr add --labels` |
| `/assistant [provider]` | show or set this chat's default assistant provider |
| `/usage`, `/dashboard` (`/ui`), `/diag <command>`, `/help` | spend, dashboard link, one read-only `atr` command's output, everything else |
| whoami, memory, remember TEXT, forget N | only when telegram.agent is enabled. Name and memory; save a fact; forget fact N after Confirm |
| hub, swarm | only when the agent is on. Queue and workers, no LLM turn |
| label REPO ISSUE LABEL | only when the agent is on and allow_issue_labels is true. Confirm, then one hub intake label |

When `[telegram.agent]` is enabled the bot also accepts /whoami, /memory, /remember, /forget, and /label (/hosts, with /hub and /swarm as aliases, works with the agent off) (typed with a leading slash). They are absent while the agent is off. /forget and /label wait for Confirm. /remember does not.

Buttons: GitHub auth-failure and token-expiry alerts carry **Run doctor**; the
assistant's "⏳ <name> is thinking…" message (`[telegram.agent] name`, or "Atr") carries **Cancel** (only cancels that chat's
own assistant task). Button presses need a private chat and an allowed
`from.id`.

Long replies are split at paragraph / code-fence boundaries (each part stays
valid formatting, under Telegram's 4096-char limit). Replies that would need
more than 4 parts arrive as one `reply.md` document.

Telegram and Slack have no tables, so an assistant answer is flattened before
it is sent: a Markdown table becomes one line per row (`claude — 0/2 · opus`,
under a bold `Provider — Slots · Model` line), or, when a row is too long for
a phone, the first cell as a bullet with each other cell on its own
`Label: value` line. Headings become bold lines, `-`/`*`/`+` items `•`
bullets (numbered items keep their numbers) and nested items, space- or
tab-indented, one indented `◦` level; ``` and `~~~` fences and indented code
blocks (also one after a list item and a blank line) are left as written.
Back-to-back tables stay separate, and a body row of `-` cells is kept as a
row. A body row with one `|` and no leading `|` stays prose. The assistant's prompt also asks it to answer with short lists, not
tables. Slack (directly or through the hub's bot) gets the same lines as mrkdwn (`*bold*`, `~strike~`, `>` quotes,
`<url|label>` links).

Reachability: a getUpdates timeout is logged at debug; WARN after 3 failures
in a row; INFO when it recovers. Unreachable for 15+ minutes fires the
`[notify] command` hook (`ATR_ALERT_KIND=telegram_unreachable`, then
`telegram_recovered`) — Telegram itself can't deliver that alert. State shows
in `atr doctor` (`telegram reachability`), `atr status` (`telegram:` line) and
a dashboard banner.

## Dashboard

While atr is running, run `atr ui`, or open `http://127.0.0.1:7420/`. It is read-only and refreshes on its own. On the hub page, Pause refresh cancels that timer and any queued refresh until you resume; theme, tabs, filters, search (every word must match) and column sort (click again to reverse, a third time for the default order) only change what you see. The machine page follows the device theme and says Loading, not Online, until the first read. On a host with a hub service (`atr service install`) the dashboard is on the hub's port (`7421` by default): `atr ui` opens that one and prints which page it opened; on a worker-only host it opens the worker's own small page ([CONFIG.md](CONFIG.md#dashboard) has the table). Reaching it from another machine: [CONFIG.md](CONFIG.md#dashboard). On a hub, `/` is one dashboard for every worker and this machine's own page is `http://127.0.0.1:7420/machine` (on that machine only); a `--role worker` machine serves only its own small page there (name, up or draining, load, slots, what runs now, last heartbeat to the hub), on that machine only. See [hub-and-workers.md](hub-and-workers.md#hub-dashboard).

With an assistant roster the dashboard has an **Assistants** link to `/roster`: a card per assistant (chats, open items, automations, recent tasks) and the messages between them, thread by thread. It is made for a phone too: open it there and add it to the home screen. See [CONFIG.md](CONFIG.md#roster-page).

## Troubleshooting

| Symptom | What to check |
|---|---|
| `atr doctor` says a CLI is missing | Install that vendor CLI, then `atr providers detect`. |
| `atr doctor` says you are not signed in | Sign in to that CLI, then restart atr. |
| `atr submit` / `atr add` does nothing | atr is not running. Try `atr status`, then `atr service restart`. (`atr ask` / `atr tui` do not need serve.) |
| GitHub issues ignored | Watching is off, or the label is not `for:atr`. See [GITHUB.md](GITHUB.md). |
| `atr doctor` — `gh auth` FAIL | Run `gh auth login`, or put `GH_TOKEN` in `shadow.env`. |
| Cursor / Claude fail over SSH | Run atr on the desktop, not over SSH. |
| `git push` or opening a PR fails | GitHub login is missing in the running service. Never print the token. |

More detail: [HOW-IT-WORKS.md](HOW-IT-WORKS.md) and [GITHUB.md](GITHUB.md).

## Browser and desktop tasks

Tasks that need a browser or a desktop session declare `--needs browser` or
`--needs desktop` (also via MCP, HTTP, inbox files, or GitHub `needs:*`
labels). See [NEEDS.md](NEEDS.md).
