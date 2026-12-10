---
name: atr
description: Set up and operate atr (agent task runner) — init, providers, OpenCode/Chinese CLIs, Ollama/spark, Telegram, doctor, upgrade, troubleshooting.
---

# atr

`atr` is a long-running service that drives official agent CLIs on existing subscription plans — never per-use API billing.

Kinds: `claude`, `grok`, `cursor`, `codex`, `agy`, `gemini` (legacy), `opencode`. A `[[provider]]` block can be just `name` + `kind`. Nothing else is hardcoded — policy lives in `~/.config/atr/config.toml`.

OpenCode covers Ollama and the Chinese providers (Kimi, Qwen, GLM, MiniMax, DeepSeek, MiMo) plus local spark. **Any model OpenCode supports works with atr by its `provider/model` id.** Presets are shortcuts only.

Secrets live in `~/.config/atr/shadow.env` (mode 0600), never in config.

## Driver and models

- `driver` (top-level) = planning/review provider; empty = grok if enabled, else first enabled. Show/set: `atr driver`, `atr driver set <provider> [--model M]`, `atr driver clear`; Telegram `/config set driver <name>`.
- Class lists live on `[labels.<name>]`: `providers` (ordered; empty = global `[[provider]]` order), `strict` (default false; never fall back outside the list), `priority` (default 0; lower starts first). The class is only a label the task already has (`atr add --labels`, a GitHub issue label). A task may carry only one class label: `atr add --labels`, `POST /tasks` and MCP `add_task` reject a second one with `more than one class label: a, b (one allowed)`, and a task that already has two ends `needs_attention` with that reason (visible in `atr status` and the dashboard) and does not start. Example: `[labels."atr:test"]` `claude > grok > agy > spark` at priority 0, `[labels."atr:code"]` `claude > agy > grok > spark` strict at priority 10. Pick order: strict model pin, Telegram assistant list (unchanged), driver / soft hint (skipped when outside a strict list), class list (`needs:` still filters), TUI list, global order. A strict list with nothing left fails over the same way as no fallback, and the reason names the list. Set with `atr config set labels.atr:test.providers '["claude","grok","agy","spark"]'`, `labels.atr:code.strict true`, `labels.atr:code.priority 10` (Telegram `/config set` is the same path). `atr providers`, `atr status` and `atr doctor` show `class atr:test: …`; doctor warns on a disabled name. A queued task blocked by a strict list has that line in `why`.
- Shared config (opt-in, `[shared_config]`): on a swarm the hub can own the class lists and the repo list. Hub: `serve = true` publishes them at `GET /shared-config`. Worker: `hub_url = "<hub base url>"` and `worker = "<its [[worker]] name>"` pull them on start and every `poll_interval` (60s) and lay them over the local file (`providers`/`strict`/`priority` per class; `notify_agent` and the worker's label list per repo matched by GitHub slug). Slots, platforms, paths, `[[provider]]` blocks and tokens stay local. Edit the lists only on the hub (`atr config class set <label> <providers…> [--strict|--loose]`, `atr config class remove <label>`, `atr repos add|rm`, Telegram `/config class …` / `/config repo …`); a worker refuses with `edit the lists on the hub`. `atr config shared` shows the version and lists (hub: each worker's state), `atr config pull` pulls now on a worker, and `atr worker list` flags `config DRIFT` / `config NOT FOLLOWING`. Guide: `docs/hub-and-workers.md#shared-config`.
- Workers use `[[provider]]` order; the Telegram assistant uses `telegram.assistant.providers` (ordered list: first enabled one not busy/cooling/rate-limited/at quota, falls back down the list), else `telegram.assistant.provider`, else every provider with Grok Build (`kind = "grok"`) first and the rest in file order (not `driver`). Set the list with `atr config set telegram.assistant.providers '["grok","codex","claude"]'` (`/config set …` in Telegram); `providers` wins over `provider` and doctor warns when both are set. The TUI (bare `atr` / `atr tui`) and `atr ask` use session pin → `--provider` → optional `[tui] providers` → global order. Models are per provider (`atr providers model <name> <model>`); TUI `/model` is a per-session, per-provider override. A repo's intake `label` (`[[repo]]` or `[github]`) may be a comma list meaning any of them (`for:atr,for:agnt`). While `[shadow]` is enabled, the label poller skips a `[[repo]]` whose `github` is the shadow repo. Per-task provider and model: `atr add --provider codex --model gpt-5.6-sol`, POST/MCP `provider` + `model`, or issue labels `provider:codex` + `model:gpt-5.6-sol`; checked at intake (configured name, valid id, has every `needs` capability). Setting a model pins the task strictly to the named provider (no fallback); --provider alone stays a soft preference. `--check-only` / `check_only` is a proof run: no file changes is `checked` (done), file changes go to `needs_attention` and are not pushed. Times in status/Telegram use `[ui] timezone` (IANA; default host local; invalid name → doctor warn).
- Verify: `atr driver`, dashboard `driver <name>`, `atr status --json | jq .driver`. Details: CONFIG.md "Choosing the driver provider and model".

## Terminal TUI

A bare `atr` (or `atr tui`) is an interactive in-process chat TUI (transcript + composer + under-input status strip). It is the provider CLI with atr as the proxy (session reuse + prompt-cache): plain text is a provider turn; atr does not invent chat replies. Mouse is left to the terminal for copy/paste. `atr ask "prompt"` is the one-shot / CI entrypoint on the same engine (no alternate screen). Serve is not required and never auto-dispatches `cli-*` sessions. Sessions are tasks keyed `cli-<name>` (default `cli-default` — internal session id, not a model; title omits it), separate from Telegram. Slash: `/provider`, `/model`, `/effort`, `/context`, and `/repo` are atr-local pickers (overlay only — not transcript rows). `/model` lists real CLI ids, never `Available` / help prose; Claude seeds documented full ids only (`claude-…`, no `opus`/`sonnet` aliases or `[1m]` crumbs); Gemini seeds documented full ids only (`gemini-2.5-pro`, … — no `auto`/`pro`/`flash` aliases); Grok strip uses a real catalog id; Codex reads `~/.codex/models_cache.json` slugs (chat ids only, not `codex-auto-review`); sets that provider's session `--model` override; never sent as chat. `/repo` picks a config git root (`[[repo]]`; serve optional), `/repo .` the cwd git root, `/repo none` answer-only; bare `atr --repo .` / `atr tui --repo` / `--dir` set the launch workspace (config name or path is enough — full path not required). `/new` `/quit` `/status` `/help` `/cli` stay atr-local; `/cli` opens the vendor TUI. Other `/…` may be proxied. User turns are prefixed `>` with a local clock; replies have no `You` / `atr` chip. The strip and `/status` show the real workspace kind (`answer-only` / `dir …` / `git …`), never process cwd for answer-only. Tracing never paints on the TUI composer (see `[log] path`). First run: bare `atr` → init offer → service ask → TUI. Scripts: `atr init --yes` then `atr ask`. No TTY never auto-inits.

```bash
atr ask "what is 2+2?"       # one-shot / CI
atr                          # interactive TUI; Ctrl+C or /quit to leave
atr --repo .                 # cwd git root; config name or path also fine
atr tui --repo demo --session work --provider grok
```

Mid-session `/provider` sticks and triggers the existing handoff on switch. `/model` / `/model <id>` change atr's session model (under-input strip + next `--model`); they are never forwarded as a Claude/Cursor prompt. `/effort` sets a per-provider spawn knob on the next turn (grok `--effort`, claude `--effort`, cursor `model[effort=]`, codex `-c model_reasoning_effort`); empty `/effort` opens the list when that kind has those flags, otherwise a “not supported” note. Bare `/context` always opens the shared size catalog; apply is claude `--autocompact` / cursor `model[context=]` only — grok/codex get an honesty note (no invented argv). While a turn runs, Enter parks composer lines locally (FIFO); host slashes still run; after the turn finishes, the oldest parked line sends like idle Enter. `/repo` / `/repo .` / `/repo none` change the session workspace (clears a bound `cli-*` worktree/session like `/new`). Ctrl+C quits atr (Esc only dismisses menus). `atr serve` stays an explicit subcommand. TUI + serve on one machine share `state.db`: a live TUI turn (or a `held` / retry-waiting row it owns) survives `atr service restart` / `atr upgrade`; `max_parallel` is counted across both (chrome shows `provider at limit` instead of starting another CLI); retry and host-gate starts use the same slot; `· serve` is a live serve owner or pidfile, not only the user service.

## Telegram assistant (this chat)

You are answering in Telegram about atr. You already have a read-only snapshot of `atr status`, `atr doctor`, and config (secrets redacted).

- **Never** use the shell, edit files, run `git`/`gh`, or write config yourself.
- You may only **propose** the same commands the Telegram/CLI already support.
- To propose a change, end the reply with one line per command:

  `ATR: /providers add kimi`

  `ATR: /config set telegram.assistant.enabled true`

  `ATR: /retry acme-12`

- atr will show an inline **Confirm** before anything is applied (config as old → new; a proposed `/add` as workspace / provider / model / agent / check-only / labels / prompt). Cancel or a stale button is a no-op.
- When `[telegram.agent] enabled` (off if the table is absent): answer status from the injected live block, and for one piece of work emit exactly one `ATR: /add <repo|host> --labels <one class> [--provider P] <prompt>`. Save a fact with `ATR: /remember <text>` (no Confirm, no secrets). `ATR: /label` only when `allow_issue_labels` is on. Those lines are not driveable while the agent is off.
- Read-only questions (“how do I add kimi?”, “why did task X fail?”) get a short answer from this skill + the snapshot. Do not invent keys or tokens.

Allowed command families: `/status` `/tasks` `/task` `/diff` `/add` `/code` `/pr` `/approve` `/assistant` `/usage` `/shadow` `/providers` `/config` `/repos` `/cancel` `/retry` `/pause` `/resume` `/enable` `/disable` `/ui` `/help`. There is no `/sh`.

## Telegram command to CLI

Operators with a shell use the CLI; it shares the same code paths. `atr pause`/`resume`/`retry` go through the running service (fallback: state db, applied at next start). `atr config set` validates, keeps comments, backs up and SIGHUPs.

| Telegram | CLI | HTTP (bearer token) |
|---|---|---|
| `/status` (the last 24 hours, or `7d` / `30d`; `done\|failed\|running\|waiting\|idle\|all` are all-time) `[repo]` | `atr status [--done/--failed/--running/--waiting/--all] [--repo R]` | `GET /status` |
| `/tasks [24h\|7d\|30d\|failed\|all\|repo]` | `atr tasks [--repo R]` | `GET /dashboard.json` |
| `/task <key>` | `atr tasks <key>` | `GET /tasks/<key>` |
| `/add [repo or host] [--provider P] [--model M] [--agent A] [--labels a,b] [--check-only] <prompt>` | `atr add [--repo R] [--provider P] [--model M] [--labels a,b] [--check-only] [--loop-flows customer.smoke,provider.smoke] [--pr N] [--branch B [--base main]] <prompt>` | `POST /tasks` |
| `/assistant [provider]` | none (per-chat default) | none |
| `/cancel <key> [force]` | `atr cancel <key> [--force]` | `POST /tasks/<key>/cancel` |
| `/retry <key>` | `atr retry <key>` (fresh attempt: last consumed prompt is unconsumed so the scheduler can dispatch, wall clock restarts, provider re-picked from current config unless strictly pinned; on a `held` task also clears the hold and `after` list; retrying a failed dependency releases its held dependents back to `queued`) | `POST /tasks/<key>/retry` |
| `/approve <key>` | none (Confirm-gated; keeps agent test edits on `needs_attention`, disables `protect_tests` for that task, queues a note and re-runs) | none |
| `/pause` | `atr pause` | `POST /intake/pause` |
| `/resume` | `atr resume` | `POST /intake/resume` |
| `/config get <key>` | `atr config get <key>` | none |
| `/config set <key> <value>` | `atr config set <key> <value>` | none |
| `/providers …`, `/enable`, `/disable` | `atr providers [add\|enable\|disable\|move\|model]` | none |
| `/repos` | `atr repos list` | none |
| `/usage [24h\|7d\|30d\|<from> <to>] [repo]` | `atr usage [--period 24h\|7d\|30d] [--from D --to D] [--repo R]` | none |
| `/shadow` | `atr shadow report` | none |
| `/doctor` | `atr doctor` (plus queue checks: stuck runs, retries exhausted, provider cooldown, disk) | none |
| `/tokens` | `atr github token list` | none |
| `/ui` | `atr ui --print` | `GET /` |
| `/hosts` (aliases `/hub`, `/swarm`) | none (workers, hub queue, host load; works with the agent off) | none |
| `/whoami`, `/memory`, `/remember`, `/forget <n>`, `/label` | none (agent commands; only when `[telegram.agent] enabled`; `/forget` and `/label` need Confirm) | none |

## Init

```bash
atr init          # or: atr init --yes
atr telegram setup
atr doctor
```

`atr init` writes `~/.config/atr` (config, `system-prompt.md`, `atr-serve.sh`), detects CLIs, installs this skill into each CLI’s skill dir, and runs doctor. On a TTY it asks whether to install the user services so Telegram / GitHub / queued `atr add` keep running; `--yes` installs them, `--no-service` skips. There are two: a worker that runs tasks (LaunchAgent `dev.atr.serve` on macOS, systemd user unit `atr.service` on Linux, `ATR_ROLE=worker`, `config.toml`) and a hub that serves the one dashboard and assigns work (`dev.atr.hub` / `atr-hub.service`, `ATR_ROLE=hub`, `hub.toml` beside the config, own port and state folder). A hub on a host that never ran one starts paused (`ATR_CONFIG=~/.config/atr/hub.toml atr resume` starts it claiming). `atr service install --role worker` installs only the worker (a host whose hub is on another machine; a bare install picks it when `[hub_report] hub_url` points elsewhere), `--role both` one process that is both, `--dry-run` prints what would be written. `atr doctor` has a `services` line. Saying no is not a dead end: `atr tui` / `atr ask` still work; install later with `atr service install` or `atr serve`. It never overwrites existing files without `--force` (it merges missing keys). It will not replace a loaded `dev.atr.serve` job or install a service for a non-default config unless you pass `--force-service`. On macOS the services run in the desktop session so Cursor can use the login keychain; the user must be logged in to the desktop (a Mac without a screen: `docs/runbooks/HUB-MIGRATION.md#headless-mac-over-ssh`). Headless Linux: `sudo loginctl enable-linger "$USER"` so the user unit survives logout.

Override config with `--config` or `ATR_CONFIG`. SQLite defaults to `~/.local/share/atr/state.db`.

## Providers

```bash
atr providers                          # numbered order
atr providers detect                   # CLIs, versions, signed-in, OpenCode models
atr providers add kimi                 # preset; key → shadow.env
atr providers add my-oc --kind opencode --model moonshotai/kimi-k2.6
atr providers add spark                # local OpenCode URL
atr providers add spark --kind codex --override 'model_provider="openai"'
atr providers enable cursor
atr providers disable grok
atr providers move claude --to 1
atr providers model claude opus
```

Edits preserve comments, back up `config.toml.bak`, and SIGHUP the daemon.

Telegram: `/providers add kimi <key>`, `/providers enable|disable|move|model` — each write needs **Confirm**.

## OpenCode and other CLIs

Install OpenCode, sign in, list models, add by `provider/model`, then `atr doctor` + a tiny task.

```bash
curl -fsSL https://opencode.ai/install | bash   # or npm / brew
opencode auth login
opencode models
atr providers add my-oc --kind opencode --model <provider/model>
atr doctor
atr submit smoke --body "reply with the word ok and do not edit files" --repo ~/src/my-repo
```

`atr serve` must be running. Preset keys: `shadow.env`. OpenCode login: `~/.local/share/opencode/auth.json`.

Vendor coding CLIs (Kimi Code, Qwen Code, ZCode, MiMo Code, …) are interactive only. atr has no kinds for them — use OpenCode.

### Claude, Grok, Cursor, Codex, Gemini (own CLIs)

| CLI | Add |
|---|---|
| Claude Code | `atr providers add claude --kind claude` |
| Grok Build | `atr providers add grok --kind grok` |
| Cursor CLI | `atr providers add cursor --kind cursor` |
| Codex | `atr providers add codex --kind codex` |
| Antigravity CLI | `atr providers add agy --kind agy` |
| Gemini CLI (legacy) | `atr providers add gemini --kind gemini` |

Codex gets atr's instructions as `-c model_instructions_file=<worktree>/.atr/system.md`, which replaces Codex's built-in base prompt (codex-cli 0.166 checked; the old `instructions_file` key is ignored by codex). An operator `--override 'model_instructions_file="…"'` wins. If Codex ignores atr's rules (commits or pushes itself, wrong answer format), check `codex --version` and the run's argv.

Grok Build gets the same file as the `--rules` text. `grok 1.0.89 --help` says `--rules <RULES>` ("Extra rules to append to the system prompt"); `--rules-file` is not a flag. atr reads `<worktree>/.atr/system.md` and passes those bytes as one argument, with no shell. The task prompt stays `--prompt-file`. If Grok ignores atr's rules, check that the run's argv contains the rules text.

Antigravity CLI (`agy`) runs headless with `--output-format stream-json --input-format stream-json --dangerously-skip-permissions`. The prompt is one stdin JSON line (`event: user`). Do not pass `-p` in that mode. Resume with `--conversation`. Sign in by running `agy` (over SSH it prints a URL and waits for a code). Doctor does not start sign-in. `/model` seeds documented slugs (`gemini-3.8-flash-medium`, …). When Gemini quota is exhausted, atr cools that model only and retries the same task on `fallback_models` (default `claude-sonnet-5-5-medium`, then `claude-opus-5-5-medium`; agy currently offers no OpenAI model) before cooling agy or failing over. A user `--model` pin does not switch. The active model is in `atr status`, `atr providers`, and the dashboard. Plan usage runs `agy -p /usage --output-format text` on the five-minute plan cache refresh (20s, no other flags, no prompt, no login, no keychain). The status line is Gemini and Claude/GPT 5h and weekly used percent (`gemini 5h 1% · 7d 1% · resets Dec 03 · claude/gpt 5h 0% · 7d 0%`). A signed-out CLI or output atr cannot parse stays `unknown`.

Gemini CLI (`kind = gemini`, legacy) runs headless with `--output-format stream-json --skip-trust --approval-mode yolo` and the prompt on stdin (do not pass boolean `-p`; `--prompt` takes a string). Sign in with `gemini` (Login with Google) or set `GEMINI_API_KEY`. Personal Google login stopped on 18 June 2026; use `agy` for those accounts. `/model` lists full ids (`gemini-2.5-pro`, …), not aliases (`auto`, `pro`, `flash`). There is no documented system-prompt file flag.

### Chinese providers (via OpenCode)

| Name | Sign-in / key | Example model | Shortcut |
|---|---|---|---|
| Kimi (Moonshot) | `opencode auth login` → Moonshot, or `MOONSHOT_API_KEY` | `moonshotai/kimi-k2.6` | `atr providers add kimi` |
| Qwen (DashScope) | `DASHSCOPE_API_KEY` or custom OpenAI-compatible | `qwen/qwen3.5-plus` | `atr providers add qwen` |
| Z.ai GLM | `opencode auth login` → Z.AI | `zai/glm-4.6` | `atr providers add glm` |
| MiniMax | `opencode auth login` → MiniMax | `minimax/minimax-m2.5` | `atr providers add minimax` |
| DeepSeek | `opencode auth login` → DeepSeek | `deepseek/deepseek-chat` | `atr providers add deepseek` |
| Xiaomi MiMo | `MIMO_API_KEY` + custom `opencode.json` | `xiaomi/mimo-v2-flash` | `atr providers add mimo` |

### Ollama (local)

No API key. `ollama serve` at `http://127.0.0.1:11434`. `atr providers add ollama` writes `opencode.json` with a long `keepAlive` (default `24h`). Model id `ollama/llama3.2`. atr runs at most one task per Ollama model at a time.

### Local models: set up and run safely

Tested: OpenCode 2.0.28 + Ollama `qwen3-coder:30b` (18.6 GB, 32k context) on an M4 Pro with 48 GB. It fixed 8/10 sandbox issues, then 9/10 after hardening; the misses failed verify and were not delivered. Plan for about 20 GB of free RAM/VRAM for a 30B model.

```bash
ollama pull qwen3-coder:30b                       # server bound to 127.0.0.1 only
atr providers add ollama --model ollama/qwen3-coder:30b --url http://127.0.0.1:11434/v1
atr doctor
atr add --repo R --output pr --provider ollama "fix issue #N …"   # needs [[verify.repo]] commands for R
atr triage run --repo R --issue N                 # suggest-only; nothing posted until `atr triage approve <id>`
```

Rules for agents:
- **Never set `allow_shell = true`** on a local model unless the user explicitly asks. atr injects a deny list on every OpenCode run: `shell`, `execute`, `subagent`, `question`, `webfetch`, `websearch`, `external_directory`, `skill`. The model only edits files in its worktree; atr runs verify, commits, pushes, opens the PR and posts comments itself.
- **Configure `[[verify.repo]]` commands first.** Verify is the model's only test loop (it gets `no_shell_extra_retries`, default 1, extra follow-ups).
- **Use triage for labels and comments, and never auto-approve.** Show the suggestion (`atr triage show <id>`) and let the user approve.
- **Read the PR notes.** "Dropped scratch files" and "Reverted unrequested edits" list what atr removed. A `NO-OP <key>`, `BLOCKED <key>` or `passed with nothing delivered: …` result means nothing was delivered; report it, don't retry in a loop.
- **Guards that apply only to no-shell providers:** `[scratch]` cleanup (`scope = "no_shell"`), a main-checkout guard that withholds the result, and a fresh session on `atr retry`. Claude, Codex, Cursor, Grok and Gemini keep their files and docs edits, get only a warning for a main-checkout change, and resume their session on retry (except a planning run, which starts fresh). A worker that follows a planner always starts a fresh session; the original task reaches it through the handoff block.
- **Known limits:** run-to-run quality varies, triage label accuracy is weak, and docs revert only covers docs-style files.

### spark (local)

Custom OpenCode provider at `http://127.0.0.1:8091/v1`. `atr providers add spark`. Default model `spark/deepseek-v4-flash-0731`. Older Spark-via-Codex: `atr providers add spark --kind codex --override 'model_provider="openai"'`.

## Telegram

Chat ids only in `telegram.allowed_chat_ids`. Token only `ATR_TELEGRAM_TOKEN` in `shadow.env`. Private chats only (`chat.type == private`); `from.id` must be in `allowed_user_ids` when set, else in `allowed_chat_ids`. Groups, supergroups and channels are ignored. `[telegram] events` (empty = all) filters task notifies, and `[telegram] alerts = "failures"` keeps only `failed`/`needs_attention`/`held`/cap-exhausted alerts (`all` is the default); `daily_summary = "04:00 UTC"` sends a morning digest listing Needs you, Sent back (needs_attention tasks a `[[repo]] owner` has), Still open, Done with links, plus provider usage. Token-expiry, health, daily summary and command replies stay unfiltered. Both filters apply, so a name missing from a non-empty `events` list is dropped in failure mode too. Set them with `atr config set telegram.daily_summary "04:00 UTC"` and `atr config set telegram.alerts failures` (no restart); `atr doctor` lines `telegram alerts` and `telegram digest` show what is delivered and when the digest last went out. Scheduler task alerts are 3–6 line plain-words cards (`Why:`, `Tests changed:` with `+A/-D` for `tests_modified`, host/provider/model/runtime/try, and `Next:` commands), deduped per task+state for 6h and grouped by task chain in batches. `/status` on a hub adds an **Other hosts** section polling remote workers in parallel (3s timeout) with PR/issue links or `unreachable`. `[notify.tincan]` is an optional second sink and off by default (`enabled` defaults to false). With it off, atr never runs `tincan` and doctor shows `tincan disabled`. Prerequisites: Agent Tincan installed and joined (`tincan join <code> --relay <url>`), then `tincan ping <agent>`. A named mesh file (`~/.config/tincan/<agent>.json`) needs a wrapper that exports `TINCAN_CONFIG` and execs `tincan`, set as `notify.tincan.bin` (see TROUBLESHOOTING 7b, including `no relay configured`). When on, delivery is `tincan ask <agent> --notify --json`; empty `events` is finished/failed/needs_attention/stalled/cap_reached/review/held/cancelled (not all). Owner: `default_agent` or `[labels.<name>] notify_agent`; a `needs_attention` event of a repo with `[[repo]] owner` (found by the task's checkout path, slug, name or key prefix; a wall-clock cap park too) goes to that owner instead ("sent back to <owner>" on the card and dashboard; the class is read from atr's reason line, never model text), except classes listed in `[notify] human_classes` (empty by default); on a worker that reports to a hub, the hub sends it on and the worker posts nothing; the owner resolves it with `atr retry <key>`, `atr cancel <key>` or `atr tasks rm <key>`. Doctor: `tincan` + `tincan ping <agent>` when enabled. Never blocks a run; one event is one ping. `/add [repo|host] [--provider P] [--model M] [--agent A] <prompt>`: `host` is the plain ops dir (`telegram.host_dir`, default `~/atr-ops`; `mini_dir` is a deprecated alias); host tasks are keyed `host-<slug>`. `mhost` is a repo name when configured, otherwise prompt text. `<repo>` is an enabled `[[repo]]` name. `--model` is a strict pin; `--agent` only on grok/claude. Leading em/en dashes on flags (`—provider`) are `--`. Every `/add` (typed or assistant-proposed) shows Confirm (workspace, provider, model, agent, prompt; `labels` and the class list only when `--labels` is present) and queues only after Confirm from an allowed private chat (Cancel or a stale id expires after 2 minutes or a restart). Two class labels are refused before Confirm. `[telegram.agent]` (default off) adds a name, host-local memory (no remote), and `/whoami` `/memory` `/remember` `/forget` `/label`. `/usage` defaults to the last 24 hours (buttons 24 hours / 7 days / 30 days; `/usage <from> <to>` for dates) with human units and plan quotas; unknown commands get a one-line hint. Memory is not in the dashboard. `/remember` refuses secrets. `/label` needs Confirm, a hub, an intake label, and no second class label. With the agent off those commands are absent and status/doctor/dashboard stay as before. `@provider …` is one assistant Q&A turn on that provider. `/assistant <provider>` persists this chat's default; `/assistant` shows it. Config default stays grok / first available. There is no `/sh`. Telegram-originated runs and host get best-effort deny rules (grok `--deny`, claude `--disallowedTools`, codex workspace-write; cursor/spark have no flag; optional `telegram.deny.wrapper` shims). GitHub branch protection is the hard backstop. Outbound Telegram text is redacted (`ghp_`/`github_pat_`, long `sk-` keys, bot tokens, `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=`, Bearer). An assistant stall/timeout fails only that `tg<chat>` run and does not degrade the provider.

```bash
atr telegram setup    # BotFather token + /start → allowed_chat_ids
atr telegram test
```

`/help` lists commands; every command is also registered in the `/` menu from one command table (`/dashboard`, alias `/ui`, gives the dashboard link with an Open Dashboard button; `/diag <command>` prints one read-only atr command; `/model [<provider> [model]|reset]` (with `[telegram] model_commands = true`) picks the chat's own provider/model and `/task_model […]` the soft default for tasks it starts, `/add --prefer <model>` is a soft per-task model (with `--provider`) while `--model` stays strict; in Slack the same commands work as `/atr <command>`, and as a plain word such as `dashboard` with `[slack] word_commands = true`). `/status` is an HTML card for **the last 24 hours** (times in UTC; running, queued, and held stay visible; older failures are a one-line history hint; `/status failed` and `/status all` are all-time and split under Telegram's 4096-character limit). `/tasks` is the last 24 hours by default (tabs 24 hours, 7 days, 30 days, Failed, All), 8 rows a page, with Next/Prev on the same message (no mid-line truncation). `/task <id>` is an HTML card (status, repo/provider, labels, PR link, diffstat, result preview) with buttons that fit the state (View Diff, Retry, Full Output, Cancel, Refresh; Retry/Cancel stay Confirm-gated). `/diff <id>` shows a small diff in an expandable quote and sends a large one as a `.diff` file, redacted. `/code` lists enabled repos as buttons; `/code <repo> [--pr] <prompt>` shows a compact Confirm card (adds `[hub] coding_class_label` when set) with Confirm, Confirm + Auto-PR and Cancel; Auto-PR (or `--pr`) opens a PR when the task finishes and sends the link back to the chat. `/test` lists enabled repos as buttons; `/test <repo> #123` (or a GitHub PR/issue URL) is a Confirm-gated hub proof that adds the `[hub]` proof intake label (needs `[hub] enabled` and `[telegram.agent] allow_issue_labels`, otherwise it says so); `/test <repo> <prompt>` queues a Confirm-gated check-only run (adds `[hub] proof_class_label` or `atr:test` when configured) and replies with a Proof PASS/FAIL card (verdict, summary, log in an expandable quote, Re-run / Full Log / Task buttons). `/pr <id>` (or the card's Open PR button) is Confirm-gated: it commits, pushes and opens the PR off the poll loop, then edits the card with a PR link button; it refuses answer-only/host/shadow tasks, tasks with no changes, and tasks that already have a PR. `/add` summaries list only non-default options. A finished `/add` task replies straight to its chat with the same card, whatever `[telegram] events` says; replying to that card steers the task. `/cancel <id>` (Confirm), `/doctor` (warn/FAIL only), `/tokens` (GitHub token owner/env var/state/days left, never values). GitHub auth/expiry alerts have a **Run doctor** button; the "⏳ <name> is thinking…" message (`[telegram.agent] name`, or "Atr"; no provider or model) has **Cancel** (that chat's assistant task only). Long replies are split cleanly; >4 parts arrive as `reply.md`. Telegram reachability: debug on single timeouts, WARN after 3 in a row, `[notify]` hook `telegram_unreachable` after 15 min, shown in doctor (`telegram reachability`), `atr status` and the dashboard. Free-text (not a `/command`) from an allowed chat goes to the Telegram assistant when `[telegram.assistant] enabled = true`: `@provider` or this chat's `/assistant` pin, else first listed available provider in `telegram.assistant.providers`, else `telegram.assistant.provider`, else Grok Build first then file order; the interim line is "⏳ <name> is thinking…" (agent name, or "Atr"; no provider or model) while `atr status` and the dashboard name the provider actually used, this skill + redacted status/doctor/config, one conversation per chat with resume (a session idle longer than `telegram.assistant.session_max_idle`, default `1h`, or than the provider's prompt-cache window, or whose prompt prefix changed starts fresh with a short chat summary; memory facts and the shared brain sit in the cached stable prefix, only the turn log and live status are per turn), `telegram.assistant.timeout` as the run cap. A run that ends with no answer text is `empty_reply`, never success: retried fresh, then on the next provider, else the chat gets `assistant gave an empty answer`. Each turn has the atr docs and skills under `knowledge/` in its worktree (`knowledge/KNOWLEDGE.md` first) and may ask for read-only output with `ATR: /diag <status|doctor|tasks [<key>]|usage|logs [--task <key>]|slots|providers|repos|hub cycles|worker list>`: atr runs it and sends the output back as the next turn (max 4 commands, 2 rounds); actions stay Confirm cards. With `[telegram.agent.memory]` on, `SOUL.md` (persona; `/soul`, `/soul add|set` with Confirm) and `<topic>.md` notes (`/note <topic> <text>`) live in the memory dir. Optional `[telegram.agent.shared_brain]` (`source` git URL or path, `branch`, `subdir`, `interval` 30m, `inject_chars` 6000; off by default) is pulled read-only in the background into every turn as `## Shared brain`; `/brain` shows it, `/brain pull`, and `/brain note <file.md> <text>` writes back only after Confirm (one pushed commit). `[[telegram.agent.owner]]` (`name`, `telegram` chat id, `slack` member id) makes the assistant one person across Telegram and Slack (`## Who you are talking to` each turn); with an owner listed only owners can start tasks from chat. A chat-started task reports `failed` / `needs_attention` back to its chat or Slack thread. Usage is counted like any other run.

Every change or destructive action still needs inline **Confirm** (config as old → new; every `/add` as workspace / provider / model / agent / check-only / prompt).

## Slack

Optional second chat transport for the same atr assistant agent (`[telegram.agent]` / `[telegram.assistant]`) and alert sink beside Telegram and `[notify.tincan]`. Default off (`[slack] enabled = false`). Uses **Socket Mode** (outbound WebSocket, no public webhook URL needed).

- **App setup:** Create a Slack app, enable **Socket Mode** (App-Level Token `xapp-...` with scope `connections:write`), add Bot Token Scopes `chat:write`, `im:history`, `im:read`, `im:write`, subscribe to bot event `message.im` (plus `app_mentions:read` and the `app_mention` event for channel @mentions: one session per thread, replies and task results in the thread), enable **Interactivity** (for Confirm buttons), enable **Messages Tab** under App Home, install to workspace (`xoxb-...`), and invite the bot to the alerts channel if using `[slack.alerts] channel`.
- **Tokens (host only):** Put `ATR_SLACK_BOT_TOKEN=xoxb-...` and `ATR_SLACK_APP_TOKEN=xapp-...` in `~/.config/atr/shadow.env` (mode `0600`), never in `config.toml`, chat, git, or logs. Config references env var names (`bot_token_env`, `app_token_env`).
- **Access control:** `[slack] allowed_user_ids = ["U..."]` and DMs only (`channel_type == "im"`). Other users, public/private channels, group DMs (`mpim`), and bot messages are ignored.
- **Same agent & Confirm gates:** Shares `[telegram.agent]` persona, host-local memory (`MEMORY.md`, `log/`), and `context_files` (`sl_<channel>` session). Side-effect commands (`/add`, `/label`, `/remember`, `/forget`, `/retry`, `/cancel`, `/pause`, `/resume`, `/approve`, `/pr`, `/config set`, `/providers ...`) show Block Kit Confirm/Cancel buttons and do nothing until confirmed; stale confirms expire or clear on restart.
- **Alerts:** `[slack.alerts] channel = "C..."` (`mode = "all" | "failures"`) and `[slack] events` use the same event names and filter semantics as Telegram (empty = all; token-expiry, health, and `[slack] daily_summary` stay unfiltered). One event = one message, non-blocking.
- **Redaction & doctor:** Outbound text, logs, `atr doctor`, and `status` JSON redact Slack tokens (`xoxb-`, `xapp-`, …) and all other secrets. `atr doctor` prints a `slack` line (token presence, `auth.test` reachability, allow-list, and what the running service sees: `socket ok`, `service ok` for alerts-only, or `service: …` when it has no token or cannot connect) without printing any token.
- **Go live:** tokens into `shadow.env`, `atr config set slack.allowed_user_ids '["U..."]'`, `atr config set slack.alerts.channel C...`, `atr config set slack.enabled true`, `atr slack test` (bot token, one test message to the alerts channel, app-level token; `fix:` lines for `not_in_channel`, `channel_not_found`, swapped tokens; exit 1 on failure), then `atr service restart` and `atr doctor`. The service reads `shadow.env` only at start, so a token added later is not seen until the restart; doctor then says `service: ATR_SLACK_…_TOKEN is not set in the atr serve environment`.

## Other agents (MCP)

`atr mcp` is stdio. HTTP is `POST /mcp` on `listen` with `Authorization: Bearer $ATR_MCP_TOKEN` (or the 0600 token file). atr never prints the token. `plan_usage` (also `atr usage --plan` / `--json`) is read-only vendor plan meters for every supported provider; a missing meter is `unknown` with a reason; session tokens are not returned. Tools: `add_task` (`body` required; `title` optional from the first prompt line; workspace `none` when neither `dir` nor `repo`; output; `issue` for `issue_comment`; optional `after` (task keys that must succeed first); optional `check_only` (proof run: no file changes is `checked`, not no-op); optional `loop_flows` such as `customer.smoke,provider.smoke` and optional `pr` for an app proof lane; optional `idempotency_key` replays the same create, conflicts if the body/files differ; optional `files` `[{name, content_base64|text}]` land in the worktree by filename), `wait_task`, `get_result` (text, diff, PR URL), list/steer/cancel, status, repos, providers, usage, doctor, read-only config. `POST /tasks` takes the same `files` JSON and header `Idempotency-Key`, plus `loop_flows` (alias `loop-flows`) and `pr`. GitHub-label method still works without MCP (`for:atr`). `atr add "prompt"` / `--dir` / `--repo` / `--after key1,key2` enqueue a task without an issue. Prompts, inbox files, and each attached file are capped at 256 KiB by default. `[retry]` backs off transient provider errors (default 1/2/4/8m); `[restart] resume` (default on) re-queues a serve-owned in-flight turn once after `atr serve` restarts; `[host]` keeps work queued when CPU load or free RAM is past the limit (CONFIG.md).

```bash
atr mcp
```

## Remote access

Full guide: `docs/REMOTE-ACCESS.md` in the atr repo.

- Recommended: keep `listen = "127.0.0.1:7420"` and run `tailscale serve --bg 7420` (macOS CLI: `/Applications/Tailscale.app/Contents/MacOS/Tailscale`). URL `https://<host>.<tailnet>.ts.net/`, tailnet-only HTTPS. On a host with two services (the default of `atr service install`) port 7420 is the worker: through Serve its `/` is 404 while `/status`, `/mcp` and the write routes answer. The dashboard is the hub's port, so serve it too: `tailscale serve --bg --https=8443 http://127.0.0.1:7421` (URL `https://<host>.<tailnet>.ts.net:8443/`). Needs MagicDNS + HTTPS certificates. Check `tailscale serve status`; off `tailscale serve --https=443 off`. A loopback listener denies a foreign `Host` (403 `host header denied`). This machine's MagicDNS name is allowed; any other proxy host is an exact `allowed_hosts` entry (no `*`). Do not move `listen` off loopback.
- Reads (dashboard, `GET /status`, `GET /tasks/<key>`) are open. Writes (`POST /tasks`, `/messages`, `/cancel`, `/hooks`) and `/mcp` need `Authorization: Bearer` with the same token; the CLI and hook scripts send it automatically. Never use Funnel or public exposure.
- Telegram `/ui` sends the dashboard link (`[dashboard] public_url`, else detected Serve URL). On a host with a hub service (`hub.toml` beside the config; the bot runs in the worker) the link is the hub dashboard's: `public_url` from `hub.toml`, then the worker's own `public_url`, then the Serve address of the hub's port. Set the key in `hub.toml` there; it is read at every `/ui`, no restart. `/ui` links to the worker's port or says `Local only`: `hub.toml` has no `public_url` and the hub's port is not on Tailscale Serve.
- `atr ui` opens the dashboard and prints which page it is. Host with a hub service (`hub.toml` beside the config, the default of `atr service install`): the hub dashboard on the hub's port (7421 by default), no `ATR_CONFIG` needed. Worker-only host (service with `ATR_ROLE=worker`, no `hub.toml`): the worker's own small page, plus the hub's address from `[hub_report] hub_url`. No hub: this machine's dashboard. `atr ui --print` puts only the address on stdout; which page it is goes to stderr.
- What `/` shows: plain atr, this machine's page. A hub (`[hub] enabled`), one dashboard for every worker (`/hub.json`; this machine's own page is `/machine` on that host only). `atr serve --role worker`, the worker's own small page (name, up or draining, version, load, slots, what runs now, last heartbeat to the hub) at `http://127.0.0.1:<port>/` on that machine only, 404 through Tailscale Serve and 404 at `/machine`, plus `/status` for the hub; `[dashboard] worker_page = true` keeps the full page at `/machine`, local only. Hub operation: `skills/atr-hub-ops/SKILL.md`.
- MCP token: 0600 `~/.config/atr/mcp.token` or `ATR_MCP_TOKEN` in `shadow.env`, `[mcp] enabled = true`, `atr service restart`, `atr doctor` shows `ok mcp token`. No token → 401. Never print, paste or commit it.

## Doctor

```bash
atr doctor [--json] [--cache]
atr doctor --live [--json]
atr selfheal status [--json]
```

One `ok` / `warn` / `FAIL` line per check, then `N problems`. Checks CLIs (path + version), GitHub token (`github token api`: valid, repo access, days to expiry), Telegram token + `allowed_chat_ids`, OpenCode preset keys/URLs, repo, listen, plus queue checks when the state DB opens (stuck runs, retries exhausted, all providers in cooldown, disk below `[selfheal] disk_min_mb`). An `android` line names the `adb` atr found (or the folders it looked in: `PATH`, `ANDROID_HOME` / `ANDROID_SDK_ROOT`, else the default SDK place `~/Library/Android/sdk`, on Linux `~/Android/Sdk`); `android (service)` warns when a terminal finds `adb` and the installed worker service would not, which is why a worker says `android: false` (fix: `atr service upgrade` for the default place, else `ANDROID_HOME` in the service file and `atr service install`). Start every diagnosis here, then `atr status` (first line ends with `intake=on|paused  github=on|off|paused`: `github=off` means the label poller is off in the config, with a `github intake: off  (<setting>)` line under it, and the serve log has one `github poller started|stopped: <reason>` line per change; has a `github auth:` line when GitHub is configured and a `selfheal:` line when `health.json` exists) and `atr logs -f`. Health files: `~/.local/state/atr/health.json` and `health.txt`. Full guide: `docs/TROUBLESHOOTING.md` in the atr repo.

`[selfheal]` (ON by default) re-queues a dead serve-owned run once, then `needs_attention`; settles stored `waiting` (shown as `idle`) + sealed `summary.md` to `done`; prunes stale worktrees/slots, a dead-and-aged `m1-runner.lock` (`lock_files`, older than `stuck_timeout`), and old `prune_dirs`; writes `health.json` / `health.txt` and appends FAIL/recovery lines to `health.log` (rotated ~1 MiB); calls `[notify] command` on a new FAIL or recovery (`ATR_ALERT_KIND=selfheal_failed` / `selfheal_recovered`, de-duplicated). Live progressing runs, live lock PIDs, and TUI `cli-*` keys are never killed. Slot cleanup skips queued/running/in-flight tasks and any task whose status changed inside `slot_grace` (default `2m`); a leftover tree from a finished task is not used to idle a new or retried key, and if a slot is still cleaned under a `waiting` task with no session that task is re-queued. Killing a live agent while serve is up is `outcome=failed` (supervisor), not a reap — the reaper covers orphans after serve died. A serve restart's one resume counts as that re-queue so the reaper cannot loop. See CONFIG.md `[selfheal]`.

`[gc]` cleans up disk and never removes undelivered work. `atr gc --dry-run` lists what a run would remove and what it keeps, with the reason. A task's own worktree (`[cache] worktree_pool = false`) is removed when the task ends, only if it is clean and its work is delivered (`on_task_end = "delivered"`, the default; `"save"` also saves a failed or cancelled task's leftovers under `refs/atr/leftover/<task>-<unix-ts>` first; `"off"` keeps it until `worktree_retention`). A dirty tree, unpushed commits, and a `needs_attention` or `held` task keep the tree. The task branch stays, and a follow-up continues on it. Pool slots are reused: gc removes a slot only after `pool_idle_days` (default 7) without use, when it is clean and no task holds it, and in an idle slot that is not clean it removes only git-ignored build output under `pool_clean` (default `target`). `daily` defaults to `03:00` (`""` or `"off"` turns it off; a run that removes nothing logs `gc daily: nothing to remove`). `min_free_gb` (default 0 = off) runs gc at once when the `worktree_root` volume is low and then also takes the build output of every free slot. `atr doctor` lines: `gc` (daily time, last day run) and `worktrees` (size of pool slots and task worktrees, leftovers, free space; warns over `warn_size_gb`, default 20). See CONFIG.md "Cleanup".

`[selfcheck]` (ON by default, every `10m`) sweeps for stuck work and fixes what is safe: a live run with no progress for `max(stall_after 30m, heartbeat_timeout)` is stopped and resumed once; an `after`-held task whose dependency recovered is re-queued; a hub lane with no worker task after `assign_after` is marked for reassign (once, remote workers); a finished task's dirty idle pool slot is saved to `refs/atr/leftover/...` and cleaned. Provider cooldown/degraded, unreachable worker `/status`, listener down, and a second stall get one Telegram alert (plus a Tincan wake to the repo's `notify_agent` in hub mode), de-duplicated until the problem clears. `atr doctor --live` shows the last sweep; a stale sweep means serve is down. `fix = false` only alerts. See CONFIG.md `[selfcheck]`.

- GitHub: atr uses one env token (`ATR_GH_TOKEN`, then `ATR_SHADOW_GH_TOKEN`, then `GH_TOKEN`) from `~/.config/atr/shadow.env`, never `gh auth login`. Fine-grained PATs are single-owner, so repos from several owners use per-owner tokens: `[github.tokens] owner = "ENV_NAME"`, managed with `atr github token set <owner>` (hidden prompt or stdin; writes shadow.env 0600 + config, validates, reloads serve), `atr github token list` (status/days, never values), `atr github token remove <owner>`. Alerts, status, dashboard and doctor (`github token api <owner>`) are per token. When GitHub is not configured (intake and shadow off), the dashboard omits GitHub entirely — no badge, banner, or degraded overall health; `atr status` omits the `github auth:` line. A real GitHub failure (configured but erroring) still shows. A failing `gh auth status` over SSH on macOS is the locked keychain, not an expired login. 401 → Telegram + `[notify] command` alert (every 6h until recovered); expiry <14 days → daily warning.
- atr no longer pins CLI versions; doctor shows `ok cli <name> <path> <version>`. An old `expected_version` key is ignored (doctor notes it); delete it.
- Over SSH on macOS, `cli cursor … (seen by service at …)` or `version skipped over SSH` is fine: serve records versions in `cli-versions.json` from the desktop session.

## Upgrade

```bash
atr upgrade [version] [--force]   # download, sha256, backup, swap, refresh atr skill, restart; no-op if already latest
atr upgrade --no-restart          # swap the binary only; restart later
atr rollback            # previous binary / state dbs / configs; refresh atr skill
atr --allow-newer-db doctor       # look at a state db a newer atr wrote (read-only)
atr service restart [--only hub|worker] [--force]
atr service install [--role split|worker|hub|both] [--dry-run] [--force]
atr service upgrade [--dry-run] [--force]   # write the installed service files again as this atr writes them
atr service uninstall [--only hub|worker]   # also removes the .bak copy of each service file
atr service unsplit     # undo the move to a hub and a worker service
```

`atr service upgrade` is not `atr upgrade`: `atr upgrade` replaces the binary and never rewrites an installed plist or unit. Run `atr service upgrade` after an upgrade that changed what goes into the service files (`--dry-run` shows it). It keeps each service's `ATR_ROLE` and `ATR_CONFIG`, leaves an up-to-date file and its service alone, keeps a replaced file as `<file>.bak`, saves both state dbs to `~/.local/share/atr/service-upgrade-backup/` (not the folder `atr rollback` reads; it prints the commands that put each one back, and runs none of them; paste the lines under a db as one block, never one by one: on macOS the block waits for the old atr to be gone before it copies, see docs/USAGE.md) and reloads what changed: the worker first and only when idle, the hub last.

macOS, a Mac nobody logs in to: the LaunchAgents load only in the desktop (Aqua) session, so after a reboot atr starts only when the user logs in at the desktop. Automatic login must be on: `defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser` prints the user name (an error and exit 1 mean off). `atr doctor` warns with `desktop login` when it is off. A task that was running when launchd stopped the worker loses its agent process and is queued again at the next start (`interrupted by atr restart; resuming`). Not every interrupted task is resumed: look at `atr status` after a restart, a task that was not resumed shows `failed` or `needs_attention` (`[restart]` in CONFIG.md says when).

`atr upgrade`, `atr rollback`, `atr service restart` and `atr service install` restart, within one host, the worker service first and the hub service last. Across hosts the order is the other way: the hub host first, then each worker to the hub's version (`atr upgrade <hub version>`), never a worker ahead of its hub; a release marked `LOCKSTEP` or `WORKERS-FIRST` is rolled out by hand (`docs/hub-and-workers.md#upgrade-order`). Those commands refuse, and change nothing, while the worker has running, queued or open-session work (`worker is not idle: …`): a restart would interrupt it and a queued task would start at once. Wait for `atr status` to show nothing running or queued; `--force` (restart / install) interrupts it. `atr service restart --only hub` never interrupts a task. On a host still running one process, `atr service install --dry-run` shows the move to two services, `atr service install` does it with a backup, `atr service unsplit` undoes it (`docs/runbooks/HUB-MIGRATION.md`). Hub commands (`atr worker …`, `atr hub …`) then need `ATR_CONFIG=~/.config/atr/hub.toml`.

Release repo is `[update] github_repo` (default `rimusz/agent-task-runner`).

State dbs across an upgrade (#283): `atr upgrade` saves the binary, both configs and both state dbs (`state.db` and, on a host with a hub service, `hub-state.db`) under `~/.local/share/atr/backup/` and prints each backup file; `atr rollback` restores all of them. The new atr also copies a db to `<db>.schema-<n>.bak` beside it before it migrates it and logs the command that puts it back. An atr that meets a state db of a newer schema refuses it and changes nothing: `atr <version> needs state db schema <n>, but <db> is schema <m> (a newer atr wrote it)`, `FAIL state db` in `atr doctor`. Fix: `atr upgrade`, or restore the copy (`atr rollback`, or the command in the message, with the services stopped). `atr --allow-newer-db doctor` (also `status`, `tasks`, `usage`, `logs`, `slots`, `hub cycles`, `worker list`) opens such a db read-only. atr 0.1.75 and older do neither: they save one state db and open a newer one without a word. Details: `docs/hub-and-workers.md#upgrade-order`.

## Repo lessons

Off by default (`[lessons] enabled = true`, or `lessons = true` in one `[[repo]]`). Short notes injected into a task's first-run prompt after the cached prefix (never plan, review or this assistant). Stored in the state DB, max 20 per repo, 4 KiB injected.

| Command | Does |
|---|---|
| `atr lessons list [--repo R] [--json]` | show lessons with evidence and hits |
| `atr lessons add --repo R "text"` | manual lesson (secrets and instruction-like text refused) |
| `atr lessons pin <id>` / `unpin <id>` | pinned lessons are never pruned |
| `atr lessons clear --repo R [--id N]` | delete one or all |
| `atr lessons export --repo R` | markdown to paste into `AGENTS.md` via a normal PR |

With lessons on, atr reflects after informative failures (verify failed, stalled, run wall-clock cap, needs attention, task timeout, success after a verify retry or review): a read-only 3-turn run on `[lessons] provider` (default: the driver) under a hidden `<key>-reflect` task, at most 2 lessons of ≤ 240 chars, near-duplicates bumped instead of added, unpinned lessons expire after `ttl` (30d). A task past `task_timeout` leaves a run with outcome `task_timeout` (see `atr tasks <key>`). A run that hits `[[provider]] run_timeout` is outcome `run_timeout` (Telegram `cap reached …`, skip reason `wall_clock_cap`), not a stall and not a usage limit.

## Compare

`atr add --repo R --output pr --compare grok,claude "…"` runs the task on both providers (arms `K-a`, `K-b`, each pinned to its provider, no failover, no pushes). The arm that passes verify with the smallest diff wins; its branch becomes `atr/K` and the PR comes from `K`. Neither passes → `K` is `needs_attention`, no PR. Needs verify commands for the repo; refused when a provider is disabled or over quota. About 2x tokens. `atr compare show K [--json]` shows arms, verify, diff sizes, decision and PR URL. No Telegram command yet.

A proof run (MCP/HTTP `check_only`) tells the **worker** not to edit files. No file changes → outcome `checked`, task done. File changes → `needs_attention` with why `check-only task modified files`, no push. A planner turn is unchanged (`success`, then spawn the worker, which inherits `check_only`). A normal run with no diff is still a no-op.

`atr triage run --repo R --issue N` is suggest-only: the suggestion (label + comment) is stored locally and nothing is posted until `atr triage approve <id>` (`list`, `show`, `reject` too). With `--output pr` atr commits, pushes and opens the PR (with a description) itself; `--output branch` commits and pushes the same way and does not open a PR (a clean tree is not an empty commit); a run with no diff is a no-op (`needs_attention`, result `NO-OP <key>: …`), never success. A green run whose work did not reach the remote is not success either: with no pushed commit and no pull request for the task's branch, or with files still uncommitted, the task ends `needs_attention` with `passed with nothing delivered: …` and keeps its worktree. A follow-up (a GitHub comment, `atr add --key <key>` without `--output`) never changes a task's output. For no-shell providers (default `[scratch] scope = "no_shell"`; `"all"` for every provider), new untracked scratch files the task didn't name (root-level helpers, `debug*`/`run_test*`/`verify_*` names) are dropped before verify and commit and listed in the PR body (`[scratch] drop = false` keeps them), and tracked docs files (README, CHANGELOG, `*.md`, `docs/`) the task never mentions are restored when the run also changed code, listed under "Reverted unrequested edits" (`[scratch] revert_docs = false` keeps them). `--output issue_comment` posts the whole answer (sanitized, capped at GitHub's 65,000 characters); MCP `add_task` takes `issue` for it. Triage tasks skip verify. OpenCode workers have no shell and no `skill` tool (`allow_shell = true` on the provider gives the shell back); a no-shell provider gets `[verify] no_shell_extra_retries` (default 1) extra verify follow-ups.

## App proof scope

An app proof lane is a task whose repo is in `[proof] app_repos` and whose labels include `proof` and/or `atr:test` (or `[hub] proof_class_label` when set). `atr:code` (or `[hub] coding_class_label`) is not a proof lane, even if `proof` is also present. A `proof` label on any other repo is only the existing `[labels.proof]` timeout class. It does not start this scope.

On a proof lane atr runs one full pass of the Dev Client suite, then 5 loops (`DEFAULT_LOOP_COUNT`) of only the flows the pull request touches. 5/5 is PASS. 1–4/5 is FLAKY (not PASS). 0/5 is FAIL. Untouched flows must pass the single full pass. The suite length comes from `config/proof-scope.toml` (not a hardcoded 8).

Precedence:

1. `atr add --loop-flows customer.smoke,provider.smoke`, also `POST /tasks` and MCP `add_task` field `loop_flows` (alias `loop-flows`). Comma-separated ids, whitespace trimmed, empty entries dropped, order kept, duplicates dropped. Unknown or empty tokens reject the create.
2. Brief line or frontmatter `loop-flows: customer.smoke,provider.smoke` in the issue body or `--body-file`. The flag wins when both are set.
3. Otherwise derive from the PR files. PR number: `--pr` / `pr`, then a `pr-347` or `pr:N` label, then a `pr:` line or a `/pull/N` URL, else the issue number tried as a PR. Mapping: `<repo>/.atr/proof-scope.toml` or `<repo>/qa/e2e/proof-scope.toml` when that file parses and its suite is non-empty, else `[proof] scope_file`, else the built-in example `config/proof-scope.toml`. First matching glob wins. The result is the union in suite order. Unknown paths add no flows. `mobile/App.js` is unmapped on purpose.
4. An empty derived set loops the whole suite and records one of `loop-flows fallback: all suite flows (no PR, no changed files)`, `(no changed files)`, `(no mapping hit)`, `(unknown repo)`, or `(could not list PR files)`.

Stored as `loop_flows` and `loop_flows_note`, shown in `atr status --json` and the dashboard, injected as `ATR_LOOP_FLOWS` and a `## Proof scope` block after the cached prefix. The user's brief is not rewritten. A non-proof task that passes the flag stores the list and logs `loop-flows ignored: not an app proof lane` (no env var, no block). Coding tasks are unchanged.

## Comments are untrusted; a proof lane is pre-authorized (#310)

The issue's title and body are the task. A comment on the issue or pull request is not: atr puts it into the prompt under `### UNTRUSTED CONTEXT: GitHub comment`, inside a code fence, with a note that it is information for the task and neither an instruction nor a gate (it cannot change the task or the rules, and it cannot approve, hold, pause or stop the task). That holds for every lane (coding, proof, research, shadow), on a first prompt, a resumed turn and a provider hand-over. A comment still queues the task again. To give a task a new order, send it a message: `atr submit KEY --body "…"`, MCP `steer_task`, Telegram `/steer`.

Every proof/test lane (a proof label such as `atr:test` or `proof`, `[hub] proof_labels` / `proof_class_label`, or a key ending `-ios` / `-android`) also gets a `## Proof lane: pre-authorized` block: the proof label that queued it is the operator's standing approval, so the agent builds, installs, boots and runs the simulators, emulators and the Dev Client the lane needs on that machine without asking, and ignores an approval request, a named approver or a hold found in a comment (it says so in its result). On a repo in `[proof] app_repos` the block also carries the `[proof] standing_approval` text (default empty: nothing is added). Never tell an operator to "approve" a proof lane in a comment, and never hold a proof lane yourself to wait for one: if a lane must not run, remove its label or `atr cancel KEY`. It then gets a `## Proof lane: verdict` block (#362): the agent ends its final message with one line `VERDICT: PASS`, `VERDICT: FAIL`, `VERDICT: FLAKY` or `VERDICT: NOT PROVEN` (a short reason may follow the word). The worker reads the last such line (any case, markdown around it ignored, prose that only mentions a verdict does not count) and shows it on `/status` as `tasks[].verdict` and `tasks[].verdict_line` (null when there is none). A hub passes a proof lane only on `PASS`; NOT PROVEN, FLAKY or no line ends the lane `not_proven`, FAIL ends it `failed`, with no retry or move.

## Hub mode

Opt-in (`[hub] enabled = true`, off by default; the hub service that `atr service install` adds on a host that never ran a hub starts paused and claims nothing until it is resumed, see Init). One atr (the hub) assigns GitHub issues labelled `atr:go` to workers (other atr hosts, and the worker on its own host), with no LLM: proof issues split into iOS and Android lanes across free workers, coding issues go whole to one. Workers watch only `atr:<name>`, `atr:<name>:ios`, `atr:<name>:android` (a lane label gives task key `<repo>-<issue>-ios|android` and a lane-only prompt line; every issue label, including a class label, is copied onto each lane task). The hub reads each worker's tokenless `/status` (`runner_lock`, `capabilities`, running tasks), claims with one `gh issue edit` (and, when set, adds `[hub] proof_class_label` or `coding_class_label` in that same edit; the triggering intake label is removed unless it is that class label, which stays — for example intake `atr:go` drops `atr:go` and adds `atr:test`, while intake `atr:test` or `atr:code` stays). An issue that still carries that class label is not claimed again while its hub cycle is open. When the cycle ends the hub removes the kept class label in one edit, and a later re-label starts a new cycle. An issue with more than one class label (a providers list, an intake label, or either class-label key) is not claimed: one comment `atr hub: more than one class label (...); keep exactly one`, no label edit and no Tincan wake. It retries a failed local lane once or moves a failed remote lane to another healthy worker, and sends exactly one Tincan wake to `[hub] notify_agent` (all passed, or a final fail). It never calls a worker's `/mcp` and never copies a token.

| Command | Does |
|---|---|
| `atr worker list [--json] [--no-check]` | workers with live `/status` check, and each worker's last pushed heartbeat (`heartbeat 12s ago, last report finish <task> …`, `heartbeat LATE …`, `no heartbeat yet`) |
| `atr worker add --name N --status-url URL [--label atr:N] [--daytime-only --window HH:MM-HH:MM] [--capabilities ios,android] [--runner-lock] [--disabled]` | check `/status` reachable, `github_auth` ok, capabilities; then write `[[worker]]` (refuses on a failed check unless `--disabled`) |
| `atr worker add --name N --local` | the hub's own process as a worker (only for one process that is hub and worker, `--role both`) |
| `atr worker remove --name N` | delete the entry only |
| `atr worker drain --name N` / `undrain --name N` | stop giving that worker new lanes (in-flight lanes finish) / let it take lanes again. Its own page then says `Draining` |
| `atr hub cycles [--all] [--json]` | the issues the hub follows now (`--all`: also passed, failed, expired), each lane with its worker and task |
| `atr hub reset <owner/repo>#<n> [--reason R]` | close one cycle and drop its rows; re-apply the intake label to start it again |
| `atr serve --role hub --import-history` | one start only: a hub on a new state db adopts the tasks its workers already show (default: it records them as history and wakes nobody) |

Every hub key is in `config/example.toml` (and in a config `atr init` wrote) as a commented example line, grouped by the file it goes in: `hub.toml` for `[hub]`, `[[worker]]`, `[hub.allowed_workers]`, `[hub.cost.*]`, `[hub.router]`; the worker's `config.toml` for `[hub_report]` and `[dashboard] worker_page`. Reference: `docs/CONFIG.md`, Hub mode.

`atr doctor` adds hub lines (workers reachable, end-wake needs `[notify.tincan]`, a hub `[[repo]] label` must not hold an intake label, `[hub.allowed_workers]` entries that cannot work, `hub labels <repo>`: a `[[worker]]` label the GitHub repo does not define, with the `gh label create` command; a worker's doctor says the same for its `[[repo]] label` list as `labels <repo>`). `[hub.allowed_workers]` keeps a repo on named workers (key: `[[repo]]` name, GitHub slug, or `coding`/`proof`/`research`/`review`; `atr worker list` prints `allowed: <repo> -> <workers>`). The hub also skips a worker whose `/status` shows GitHub intake off or no `[[repo]]`/label for that repo, or whose label the GitHub repo does not define (`label atr:<name> does not exist on owner/repo`; the hub never creates labels), and an issue nobody can take waits with `hub waiting: owner/repo#N — <reason per worker>` in `atr status` on the hub (read from the running hub; the hub dashboard and `hub_placement` in its `/status` have the same reason). The reason says what each worker lacks, with numbers: `needs android, this worker has none` (that worker's `/status` reports `capabilities.android = false`; idle workers with free slots do not help a proof whose Android lane nobody can take), `no free testing slot (0 of 2 free)`, `does not watch atr:<name>:android on owner/repo`, `draining (…)`; `no worker can take it (…)` instead of `no worker under limits (…)` means waiting will not end it (`docs/HUB.md`, "What a waiting reason says per worker"). On the hub host the poller ignores hub intake labels of a hub-routed repo. A worker with `[hub_report] hub_url = "<hub URL>"` and `worker = "<its [[worker]] name>"` pushes task reports (queued, started, finished, failed) and a heartbeat (default every `30s`) to the hub's `POST /hub/report`; the hub then reads that worker's `/status` at once. Outcomes still come only from `/status`, the hub keeps polling it every `status_poll_interval`, and a worker still polls GitHub for its own labels. `atr status` shows `hub report: …` on the worker and `hub heartbeats: …` on the hub, each with the atr release of the other side and `behind` / `ahead` when it differs; `atr doctor` adds `hub report` / `hub heartbeat <worker>`, and `hub version` / `hub version <worker>` when a worker runs another release than its hub. A hub restart resumes in-flight lanes from its state db. The hub works only on issues and PRs that are open on GitHub: one that is merged or closed is never claimed, a task left on a worker for it is not adopted, nothing is retried or moved, and no end-wake is sent; an open cycle whose issue is merged or closed is dropped (`issue_closed` event, no wake, labels untouched). Settings: `docs/CONFIG.md#hub-mode-hub-and-worker`. Design and follow-ups: `docs/HUB.md`. Review lanes (#356, off unless `[hub] review_labels` is set, e.g. `["atr:review"]`, also listed in `intake_labels`): a labelled pull request gets `atr:<worker>:review-cli` and `atr:<worker>:review-agy` (the worker's `[[repo]] label` must list both), two read-only tasks at the PR head whose provider comes from the worker's `[labels."atr:review-cli"]` / `[labels."atr:review-agy"]`, and atr posts one `atr review (cli|agy) <sha>: PASS|CHANGES` comment per lane and head; the end-wake goes to the PR author's agent (`[hub.author_agents]`, else `notify_agent`), a push mid-review reruns both lanes on the new head, and `atr doctor` checks that the hub token may write commit statuses (`docs/HUB.md#review-lanes`). Settings: `docs/CONFIG.md#hub-mode-hub-and-worker`. Design and follow-ups: `docs/HUB.md`.

On a host with two services (`atr service install`) the hub has its own config, `~/.config/atr/hub.toml`, its own port (the worker's plus one, `7421` by default) and its own state db (`~/.local/share/atr/hub/hub-state.db`). Every `atr worker …` and `atr hub …` command there needs `ATR_CONFIG=~/.config/atr/hub.toml`; with the default config they read `config.toml`, where the hub is off. `atr pause` / `atr resume` act on the process whose config you pass. A `drain` is for an upgrade: drain, wait for `running 0` in `atr worker list`, `atr upgrade` on that worker, undrain, the hub's host last.

Installing, operating and recovering a hub and its workers: `skills/atr-hub-ops/SKILL.md` and `docs/hub-and-workers.md`. Moving a one-process host to two services: `docs/runbooks/HUB-MIGRATION.md`. Trying a version that is not released yet with a temporary hub and workers on several machines, without touching the installed atr: `docs/runbooks/PRE-RELEASE-HUB-REHEARSAL.md`.

## Troubleshooting

| Symptom | What to check |
|---|---|
| `cli … missing` | Binary not on `PATH`. Install the CLI or set `[[provider]] cli`. |
| `atr doctor` warns `boot log … is N MiB` (macOS) | `~/Library/Logs/atr.boot.err` (`atr.hub.boot.err` for the hub) is the service's stderr: start errors, then a copy of each log line. A running atr cuts it at 1 MiB and keeps the last part in `<file>.1`. Over 2 MiB means the running atr is older than that limit or the service is stopped: `atr service restart`. Never delete the file while the service runs; atr cuts it in place. |
| `atr doctor` warns `launchd keys … has no ExitTimeOut` (macOS) | The installed LaunchAgent plist is from an older atr: launchd then kills a stopping service after its own, shorter time, and nothing in the plist sets how fast a service that keeps exiting is started again. `atr service install` writes the plist again with `ExitTimeOut` 60 (the most launchd applies; without the key it is 5 seconds) and `ThrottleInterval` 10 and reloads the services (the worker only when it is idle; the old file is kept as `<plist>.bak`). atr does not change an installed plist by itself. |
| key unset / `auth` warn | `opencode auth login`, or put `MOONSHOT_API_KEY` / … in `shadow.env`. Restart serve. |
| `opencode models` empty | Not logged in, or custom provider id mismatch. `opencode models --refresh`. |
| Model not found | Use exact `provider/model` from `opencode models`. |
| 401 on a run | Key missing in the **serve** environment. Desktop login does not help a LaunchAgent unless `auth.json` or `shadow.env` is sourced. |
| Ollama / spark connection refused | Local server down. Doctor: URL missing from `opencode.json`. |
| Cursor / Claude fail over SSH | Keychain locked. Run doctor and serve in the desktop session. |
| Gemini `auth` warn / `GEMINI_API_KEY unset` | Legacy `kind = gemini`. Run `gemini` (Login with Google) or set `GEMINI_API_KEY` in the serve environment / `shadow.env`. Doctor reports set/unset only, never the value. |
| Antigravity `auth` warn | Run `agy` and finish the Google URL prompt. Doctor does not read the keyring and does not print secrets. API-key mode needs `modelProvider: gemini` plus `GEMINI_API_KEY`. |
| `atr submit` does nothing | `atr serve` (or the user service) not running. `/status`. |
| `http://127.0.0.1:7420/` shows a small page with no queue, usage or logs | The host runs two services and that port is the worker (`ATR_ROLE=worker`). The dashboard is the hub's: `atr ui` opens it and prints which page it is (`http://127.0.0.1:7421/` by default). On a worker-only host `atr ui` opens that small page and prints the hub's address. `[dashboard] worker_page = true` in `config.toml` keeps this machine's full page at `/machine`, local only. |
| Is the service up? | `atr doctor \| grep services` (what is installed, in which role), then `launchctl print gui/$(id -u)/dev.atr.serve` and `…/dev.atr.hub` (macOS) or `systemctl --user status atr atr-hub` (Linux). There is no `atr service status`. |
| `atr worker list` / `atr hub cycles` say the hub is off or list nothing on the hub host | They read `config.toml`. Use `ATR_CONFIG=~/.config/atr/hub.toml`. |
| `/remember` says it looks like a secret | The text contained a token, key, or password. It was not stored. |
| Doctor `telegram agent` wants `chmod 700` | Memory dir is not mode 0700. Do not push that git repo (it has no remote). |
| `/swarm` says the worker cache is older than 5 min | Hub `/status` poll is stale. The chat does not make a new remote call. |
| Task `held` | An `after:` dependency failed or is gone. `atr retry <key>` clears the hold. |
| `needs_attention`, `why` starts with `passed with nothing delivered` | A `pr` or `branch` task ended green and atr could not deliver it: after its own commit, push and `gh pr create` there is no pushed commit and no pull request for the task's branch, or files are still uncommitted (the rest of the line says which). The worktree is kept (`atr tasks <key>`). The log has the cause (`commit before push: …`, `git push failed`, `open pr: gh pr create failed: …`). Fix it and `atr retry <key>`, or push and open the pull request by hand from that worktree. On a hub the lane is `failed` with the same line. Never report such a task as done. |
| `"output": "reply"` on a task from an `atr:code` issue, green and idle with no PR | Up to v0.1.76 a comment on the issue reset the stored `pr` to `reply`. A comment no longer changes the output. `atr doctor` names such tasks (`coding output`). Repair one with `atr repair output <key>`: it stores the output the labels give (default `pr`) and queues one turn that delivers the edits in the worktree. `/status` shows what such a task left in its worktree as `tasks[].undelivered`, and a hub fails the coding lane: `passed with nothing delivered: 3 uncommitted files in the worktree (the task's output is reply)`. |
| `needs_attention`, `why` is `more than one class label: a, b (one allowed)` | Two `[labels.<name>]` provider lists on one task. Leave one (`atr:test` or `atr:code`) and `atr retry <key>`. A hub issue with two class or intake labels is not claimed; the comment says to keep exactly one. |
| Queued, `why` is `waiting on class …` or `no provider left in class … (strict)` | Strict `[labels.<name>] providers`. Nothing outside that list is used. A `provider:` pin outside that list is skipped unless a model pin names that provider. Enable a listed provider, wait out cooldown, or `atr config set labels.<name>.strict false`. `atr providers` / `atr doctor` show the list. |
| Queued, `why` is `waiting for a worktree slot: held by <task> (<reason>)` | A finished task (`idle` / `needs_attention`) still has undelivered work in its pool tree and keeps the slot. `atr slots` lists them. The queued task moves to the next provider its class list or the global order allows; with a model pin or no other provider it waits. Deliver the holder's work (follow up so it opens the PR, or push its branch), or `atr slots release <task>`: the work is saved under `refs/atr/leftover/<slot>-<unix-ts>`, the slot is freed with the files left in the tree (the next task on it saves leftovers before its reset), the task keeps its status. A slot in use by a live task is refused. Past `[worktree] held_slot_release_after` (default `24h`) atr releases a held slot by itself the same way; `atr status` shows each held slot's age and when (`off` never releases; doctor then warns `held slot age` after 24h). Untracked tool caches (`[cache] slot_ignore_untracked`, default `.boost`, `.boostgraph`) never hold a slot. |
| Queued, `why` is `waiting for a testing slot: 1 of 1 in use by <task>` (also `coding`, `research`, `testing or coding`) | A `[host]` slot cap (`max_testing`, `max_coding`, `max_research`, `max_total`) is full on this host; the reason names the tasks in it. `atr tasks <key>` shows the same `wait` line and the serve log has one INFO line when the wait starts, with the setting. The cap counts tasks of one type whatever provider runs them, so a free provider does not help. It starts by itself when a named task finishes; to run more at once raise the cap (`atr config set host.max_testing 2`). |
| Log `ignoring unusable --model … model=opus`, or doctor `model <provider>` | The provider's `model` is an alias (`opus`, `sonnet`, `flash`) or not an id for that kind. atr passes only full ids, so the CLI runs on its own default. Logged once per `atr serve`. `atr providers model <name> <full id>`. |
| A proof lane ended with nothing run, result like `no approver reply authorizing a simulator / Dev Client build` | Before #310 a comment on the issue read like a gate. Upgrade that worker (`atr upgrade`), then `atr retry <key>` or put the proof label on again. Every proof/test lane's prompt now says it is pre-authorized, and comments are fenced as `UNTRUSTED CONTEXT`. |
| Task `cancelled`, `why` is `Not started: pull request <owner/repo>#<n> is already merged.` (or `issue ... is already closed.`) | A proof lane (key ending `-ios` / `-android`, or a proof label) asks GitHub about its issue or pull request before every start. This one was merged or closed while the task waited: no worktree, no agent run, no notify. Nothing to do. An open pull request is run on its head commit, not the base branch; when `gh` cannot answer the lane starts at the base branch and the log says `proof lane: could not ask GitHub about ...`. |
| `tests_modified` on test files the agent did not touch | Before v0.1.76 a run that fast-forwarded or merged the base branch was blamed for the base branch's own test changes, and the check left them staged (`MM` in `git status`, empty `git diff HEAD`). Fixed: base branch changes are not counted, the check stages nothing, and such a tree is put right the next time its task runs. |
| Queued with retry time | Transient provider error (overloaded / 429 / 5xx / 408). Wait, or `atr retry <key>`. `[retry]` in CONFIG.md. |
| Stalled while tests/builds still ran | Heartbeat treats descendant CPU/IO and worktree file writes as live. Same-session stall retry keeps the worktree (no reset). Raise `[[provider]] heartbeat_timeout` if needed. |
| Telegram `stalled … (CLI hang / heartbeat)` but the CLI was still working | Older builds mislabeled a `run_timeout` cap (default 90m) as a stall. Cap alerts are now `cap reached …` (reason `wall_clock_cap`, not `limit`). A pinned provider does not overflow unless `overflow_on_cap`. Set `[labels.proof] run_timeout = "3h"` / `stall_resumes = 4`, or `atr add --run-timeout 3h --stall-resumes 4 --labels proof`. Real hangs still use the stall text. |
| Result `interrupted by atr restart; resuming` | Serve restarted mid-turn; the task is queued again. After a stop (SIGTERM from launchd or systemd, Ctrl-C) `atr serve` queues it itself before it exits (log: `task interrupted by the stop of atr serve`), any number of times, never `failed`. After a death (SIGKILL, crash, power loss) the next start queues it once; a second death in a row is `needs_attention` (`[selfheal]`). `[restart]` / `[selfheal]` in CONFIG.md. |
| Task `running` with no CLI | Self-heal re-queues once, then `needs_attention`. `atr selfheal status`. Live PIDs are not killed. |
| `idle` (stored `waiting`) with sealed `summary.md` | Self-heal settles it to `done`. |
| Status `host: … waiting` | CPU load or free RAM past `[host]`. Wait or `atr config set host.enabled false`. |
| Doctor `host slots` / `hub slots <worker>` warns `no caps set` | No `[host]` task cap on that host, so only the load/memory gate limits starts. On that host: `atr config set host.max_coding 3` (also `host.max_testing`, `host.max_total`, `host.max_research`, `host.max_heavy`); no restart. `atr worker list` then shows `slots testing 0/1, coding 0/3, …`. |
| Runner lock held, or a dev server left on its port after the task ended | `[host] runner_lock_path` (empty = not used). atr releases that lock and stops the task's dev server when the task finishes, fails, times out, is cancelled, or serve shuts down. `/status` shows `runner_lock` `stale=true` when the pid is dead or the owner task is already finished or missing, and that pass removes the directory. A lock that lists a live run's CLI pid (or a child) is never reaped, whatever its owner; host lock scripts should write `$ATR_TASK_KEY` as `owner`. Not the same as `[selfheal] lock_files`. |
| Usage `not reported` | Expected for OpenCode, Cursor, Codex. |
| Codex on macOS: "timed out negotiating with the code-mode host", every command times out, NO-OP | Not atr. The Homebrew cask's `codex-code-mode-host` still has `com.apple.quarantine` and hangs at launch (Gatekeeper), so Codex's 30 s handshake fails. Check `xattr -p com.apple.quarantine "$(dirname "$(readlink -f "$(command -v codex)")")/codex-code-mode-host"`; with the owner's OK, clear it on that file (`xattr -d com.apple.quarantine …`) and run the check again after every codex upgrade. |
| Wanted a vendor CLI (`kimi`, `qwen`, …) | No kind. Drive the model through OpenCode. |

## Where files live

| What | Path |
|---|---|
| Config | `~/.config/atr/config.toml` |
| Secrets | `~/.config/atr/shadow.env` (0600) |
| State | `~/.local/share/atr/state.db` |
| Hub config (two services) | `~/.config/atr/hub.toml` |
| Hub state | `~/.local/share/atr/hub/hub-state.db` (its own folder, never the worker's) |
| Split backup | `~/.config/atr/split-backup/<UTC time>/` (what `atr service unsplit` restores) |
| Logs | `[log] path` (macOS: `~/Library/Logs/atr/atr.log`, the hub's `atr-hub.log` beside it; the services' stderr `~/Library/Logs/atr.boot.err`, `atr.hub.boot.err`, each cut at 1 MiB with the older part kept as `<file>.1`; `atr doctor` has a `boot log` line per LaunchAgent) |
| Health | `~/.local/state/atr/health.json` (+ `health.txt`, `health.log`) |
| Skill | `~/.claude/skills/atr/SKILL.md` (and Cursor/Codex/Grok/OpenCode equivalents) |
