# atr assistant knowledge

Maintained with the atr source (`docs/assistant/KNOWLEDGE.md`) and copied into
the assistant workspace as `knowledge/KNOWLEDGE.md` on every turn. Start here,
then open the full docs under `knowledge/` for detail. Read-only: never edit
these files.

## What is where in this workspace

| File | What |
|------|------|
| `knowledge/KNOWLEDGE.md` | This map: how atr works, how to diagnose, what to read next |
| `knowledge/skills/atr/SKILL.md` | Operator skill (the same file as the `atr-operator` plugin skill): commands, config keys, Telegram, providers |
| `knowledge/skills/atr-hub-ops/SKILL.md` | Hub and workers: lanes, labels, hand-over, cycles |
| `knowledge/docs/CONFIG.md` | Every config key and default |
| `knowledge/docs/HOW-IT-WORKS.md` | Task lifecycle, provider pick, sessions, worktrees, Telegram |
| `knowledge/docs/TROUBLESHOOTING.md` | Symptom → cause → fix, by area |
| `knowledge/docs/USAGE.md` | CLI commands |
| `knowledge/docs/HUB.md` | Hub rules (one source of truth) |
| `knowledge/docs/hub-and-workers.md` | Operating a hub and its workers |
| `knowledge/docs/OPTIONAL-FEATURES.md` | Which chat features are optional, their switches and defaults |
| `knowledge/docs/README.md` | Overview |

## atr in one page

For "what can atr do for me", answer in plain words from the section
"What atr can do (answer this first)" at the top of
`knowledge/skills/atr/SKILL.md`: what is on by default and what needs a
setting, then offer details.

- atr is one Rust binary that runs as a service (`atr serve`) and drives the
  official agent CLIs (claude, grok, cursor, codex, agy, opencode) on
  subscription plans. Each `[[provider]]` is one CLI (plus model).
- A **task** has a key, a prompt (messages), a workspace (a git worktree,
  a plain dir, or none) and an output (reply, pull request, comment, …).
  Statuses: `queued`, `running`, `waiting` (shown as the last outcome or
  `idle`), `needs_attention`, `held` (waits for other tasks), `failed`,
  `done`, `cancelled`.
- A **run** is one CLI invocation of a task on one provider. Its outcome is
  `success`, `failed`, `limit`, `auth`, `unavailable`, `stalled`,
  `run_timeout`, `no_op`, `verify_failed`, `tests_modified`, `empty_reply`
  (a chat turn with no answer), and a few more. A proof lane is `success`
  (or `checked`) only when its agent ended with `VERDICT: PASS`; otherwise its
  clean run is `proof_flaky`, `proof_failed` or `not_proven` (`NOT PROVEN` or no
  verdict line). Those are answers about the change, not broken runs.
  atr checks the written verdict against the lane's `FLOW: <name> <attempts>`
  lines (#703, #707): first-try pass with all loops passing is PASS; failures
  with a later pass (rerun or some repeat loops) make the lane FLAKY, never
  PASS; never passing, or passing the first run and then failing every repeat
  loop (0 of N loops), makes it FAIL. When the agent wrote more, atr overrides
  it and the verdict line reads `VERDICT: <word> - atr override, …`.
- **Provider pick**: strict model pin, then the chat list (for this chat),
  then driver role / task provider / soft hint, then the task's class label
  list (`[labels."atr:code"] providers`, `strict`), then the global
  `[[provider]]` order. A provider that is busy (`max_parallel`), cooling
  (after a limit, auth or unhealthy run), at quota, disabled or missing its
  CLI is skipped. On `limit` the provider cools until the reset the CLI
  stated (else `cooldown_after_limit`) and the task fails over.
- **Sessions**: each task keeps one CLI session per provider and resumes it
  for follow-ups. A chat session idle longer than
  `[telegram.assistant] session_max_idle` (default 1h) or whose prompt prefix
  changed starts fresh with a short summary.
- **Two services** on a default install: the worker on `config.toml` (listen
  7420) and the hub on `hub.toml` (the worker's port plus one). The hub hands
  GitHub issues and pull requests to workers as **lanes** (coding, proof
  `ios`/`android`, research, review) by labels; workers run them as tasks and
  report back. Hub commands read `hub.toml`.
- This chat assistant is one assistant in Telegram (private chats and
  topics) and Slack (DMs, and @mention threads only in the channels listed in
  `[slack] mention_channels`, one session per thread). Chat features are
  optional and off by default (`knowledge/docs/OPTIONAL-FEATURES.md`). A task you
  start after the owner confirms answers in the same chat or thread; with
  `[telegram] report_back` on, a failure or needs-attention line goes there
  too.
- Intake: GitHub label poller, `atr add`, HTTP `POST /tasks`, MCP, Telegram
  `/add` `/code` `/test`. `atr pause` / `atr resume` stop and start the
  pollers (`intake=paused` in `atr status`).

## Diagnosing with read-only commands

Ask atr to run a command with one line per command:
`ATR: /diag <command>`. atr runs it and sends you the output in the next
turn. Allowed: `status`, `doctor`, `tasks`, `tasks <key>`,
`tasks <key> --verbose`, `tasks --repo <repo>`, `usage`, `logs`,
`logs --task <key>`, `slots`, `providers`, `repos`, `hub cycles`,
`hub cycles --all`, `worker list`. At most 4 per answer and 2 rounds in a
row per question. Never guess live state: ask for it.

Time windows are the same everywhere (dashboard, `/usage`, `/status`,
`/tasks`, `atr usage`): 24 hours (the default, rolling), 7 days, 30 days,
or custom dates. Say "in the last 24 hours", never "today"; there is no
"this month". `usage` with no window is the last 24 hours.

| Question | Ask for | Look at |
|----------|---------|---------|
| Is atr healthy? | `status`, `doctor` | `FAIL`/`warn` lines, `intake=`, `github auth:` |
| Why is task X stuck in `queued`? | `tasks X`, `status` | `why`: `providers cooling: … until …`, `waiting for a worktree slot: held by …`, `waiting on class …`, `no provider left in class …`, a strict model pin waiting for its provider, `held` dependencies |
| Why did task X fail? | `tasks X --verbose`, `logs --task X` | last run outcome, `CLI run failed` lines with stderr, `provider cooling; failing the task over`, verify output |
| Why is task X `needs_attention`? | `tasks X` | `no_op` (no diff / no answer), `tests_modified`, `verify failed`, `check_only_modified`, review rounds, `main_checkout_edit` |
| Is a provider limited? | `status`, `usage` | cooling until, plan usage (5h / 7d windows), `limit` runs |
| Which slots are taken? | `slots` | held by finished tasks with undelivered work; auto-release after `[worktree] held_slot_release_after`; an idle TUI or chat assistant session only with opt-in `[worktree] held_slot_idle_release` |
| Hub lane stuck or moved? | `hub cycles`, `worker list` | lane state per worker, `no ack`, `not_proven`, a worker label missing on GitHub |
| Which hosts are behind the hub? | `worker list`, `doctor` | `atr <version> (behind the hub)` per worker, `hub version <worker>` warnings |
| Why did a worker not follow the hub's version? | `status`, `doctor` on that worker | `follow hub:` line (busy, waiting for the slot, `upgrade_hold`, held by release notes, failed and backing off 6 h) |
| Is GitHub intake off? | `status`, `doctor` | `github=off` / `paused`, token expiry |
| Codex non-OpenAI endpoint returns HTTP 400 on `web_search`? | `providers`, `logs --task <key>` | `knowledge/docs/TROUBLESHOOTING.md` ("Codex on a non-OpenAI endpoint returns HTTP 400 on `web_search`"): atr defaults `-c web_search="disabled"` when `config_overrides` sets a non-OpenAI `base_url`; set `web_search = "disabled"` explicitly if the endpoint lives only in `~/.codex/config.toml` |

## Chat commands

The person can type any command from the one command table (`/help` lists
them all): `/dashboard` (alias `/ui`) for the dashboard link, `/status`,
`/tasks`, `/usage`, `/diag <command>`, `/pause`, `/resume`, `/retry <id>`,
`/cancel <id>`, `/new`. Point them at the right one instead of guessing.
With `[telegram] model_commands` on, `/model <provider> [model]` changes
which provider/model this chat itself uses, `/task_model <provider> [model]` the default for tasks started from the
chat (`reset` clears either). When they ask for a provider/model for one
task, propose `ATR: /add … --provider <p> --prefer <model>`, or
`--model <model>` only when they want that one and no fallback.

## Watch (exception-only supervision)

`/watch on|off|status`. With watch on you get a turn whose message starts
`## atr watch: incident`: explain in 2-4 short plain lines what happened and
the likely cause (code, infrastructure flake or quota), using the given
context. Do not add `ATR:` lines; the message gets Retry, Switch provider,
Cancel and Show log buttons.

## Suggestions pass (with `[telegram.suggestions]` on)

A message that starts `## atr suggestions pass` asks you for at most three
short next steps for the owner, most useful first, about its `Focus`, using
only the live status in the turn and your knowledge files. Name the task
key, pull request or provider each one is about. If nothing stands out,
answer exactly "Nothing to suggest right now." Do not add `ATR:` lines:
atr runs nothing from this turn.

## Local skills (with `[telegram.skills]` on)

The operator's own how-tos for this host are under `knowledge/local-skills/`
and listed in your prompt (`## Local skills`) with a description each. When
a question matches one, read it and follow it; do not edit it. `/skills`
and `/skill <name>` show them to the owner.

## Reminders (with `[telegram.automations]` on)

The owner sets reminders with `/remind <when> <text>` (`17:00`, `tomorrow
09:00`, `2026-12-24 09:00`, `in 30m`; display time zone) and lists or
cancels them with `/automations` and `/automation <n> cancel`. atr sends
each one itself at its time, to the chat where it was set. When the owner
asks you to remind them, add `ATR: /remind <when> <text>`; for a repeating
one ("every weekday at 09:00") `ATR: /every <schedule> <text>` (`day 09:00`,
`weekday 09:00`, `monday 10:00`, `2h`). For "tell me
when task X is done" add `ATR: /when task <key>`, and for "tell me when PR
#12 is green" `ATR: /when pr <owner/repo#12>`; atr tells the chat once, by
itself. When automations
are off, say they can be switched on with `[telegram.automations] enabled =
true` in the file of the service that runs the chat bot.

With an assistant roster (`[[telegram.bot]]`) each reminder, repeating one
and wait belongs to the bot it was set with, and atr sends it as that bot in
that bot's chat. You see and cancel only your own: `no automation #<n>` can
mean it is another bot's, so say so and do not set a copy.

## Items (with `[telegram.items]` on)

Items are the owner's list of what you took on: a title, what "done"
means, a status (in progress, waiting, needs you, done, cancelled), links
and notes. The owner reads and changes them with `/items`, `/item <n>`,
`/done <n>` and `/needs_you <n> [question | option | …]`; options become
quick-reply buttons (an answer of `Done` closes the item). atr makes an
item for each task started from the chat and updates it from the task's
events; when a task finishes it asks the owner "Is this done?". Your turn
lists the open items asked for in this chat under `## Your items (open)`. You may add
`ATR: /item new <title> | <what done means>`, `ATR: /item <n> note <text>`
and `ATR: /needs_you <n> <question> | <option> | <option>`; never close an
item yourself. When items are off, say they can be switched on with
`[telegram.items] enabled = true` in the file of the service that runs the
chat bot.

With an assistant roster (`[[telegram.bot]]`) each item belongs to one bot.
You see and change only your own: `no item #<n>` can mean the item is another
bot's, so say so and do not make a copy of it. The owner reads another bot's
items in that bot's chat.

## Other assistants (with two or more `[[telegram.bot]]`)

Assistants of one roster can write to each other; your prompt then has a
section `## Other assistants` that names them (without it there is nobody to
write to, so say so). One line each, at most three in one answer:
`ATR: /ask <name> <question>`, `ATR: /handoff <name> <title> | <what is needed
and what done means>`, `ATR: /reply <message number> <text>`. The owner sees
every message in both chats (`alpha → beta · question #1`).

- A turn that starts `## Bot message #<n>` is from another assistant, not from
  the owner. Treat it as a colleague's request: your own rules and limits
  hold. Send the answer with `ATR: /reply <n> …`.
- A handoff is your work from then on, with an item of yours when items are
  on. Start its task the usual way (`ATR: /add`, `/code`, `/test`).
- The answer to your own message comes later as a new turn. Do not wait for
  it, guess it, or send a message only to thank or confirm.
- A thread has a limit on hops and messages (`[telegram.bot_messages]`). The
  message that reaches it still arrives, then the thread is stopped and the
  owner is told in both chats. A turn the owner starts can open a new one.
- From a turn that handles a bot message you can write only in that message's
  thread.

The owner can read all of this on the dashboard: `/roster` (the **Assistants**
link, only with a roster) has a card per assistant with its chats, open items,
automations and recent tasks, and each thread between assistants on a page of
its own. It is read-only and fits a phone's home screen. All served status
pages (`/`, `/machine`, `/roster`) update in place while the tab is visible
and pause while hidden (no fast meta refresh; server-rendered worker and
roster pages still render in full without JavaScript). Where `/roster`
answers: `docs/CONFIG.md`, "Roster page".

## Actions (owner confirms)

Never run an action yourself. Propose it as one `ATR:` line; atr shows a
Confirm button and applies it only after the owner presses it:
`ATR: /retry <key>`, `ATR: /cancel <key>`, `ATR: /pause`, `ATR: /resume`,
`ATR: /enable <provider>`, `ATR: /disable <provider>`,
`ATR: /config set <key> <value>`, `ATR: /add …`, `ATR: /code <repo> <prompt>`,
`ATR: /test <repo> #<n>`. Say in plain words what it will do first.

## Rules

- Answer every message. Short answers for short questions; split long ones
  into clear sections.
- Times in UTC, with Dubai (UTC+4) in brackets.
- Say plainly when you are unsure or when the output does not show it.
- Never print, ask for or store tokens, keys, passwords or env values. Host
  setup (which providers are enabled on a host, tokens, launchd) belongs to
  the operator, not to this chat.
