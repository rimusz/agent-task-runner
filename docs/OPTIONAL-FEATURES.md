# Optional chat ("bot") features

atr's core job (intake, scheduling, providers, hub and workers, reviews, the
pull request flow) does not depend on any of these. Each one is off unless its
switch is set, so an upgrade changes nothing for a host that does not turn it
on. With all of them off atr runs exactly as before: no extra background work,
network calls or tokens. `atr doctor` shows them on one line
(`bot features: assistant off, agent off, …`, plus `chat, last 24 hours:
N runs, M tokens` while the assistant is on) and warns about a setting that has no
effect (for example a shared brain while the agent is off). Secrets stay in
the environment or `shadow.env`: they are never stored in the database, and
`/diag` output and the knowledge pack are redacted.

| Feature | Switch (default) | What it adds |
|---|---|---|
| Chat assistant | `[telegram.assistant] enabled` (false) | Free text in an allowed chat is answered by a provider CLI; knowledge pack, read-only `ATR: /diag`, empty-answer and stale-session rules |
| Agent | `[telegram.agent] enabled` (false) | Name and persona, `/whoami`, `/hosts` details, owner identity |
| Memory | `[telegram.agent.memory] enabled` (false, needs the agent) | `MEMORY.md`, `SOUL.md`, topic notes, turn log |
| Shared brain | `[telegram.agent.shared_brain] source` (empty, needs the agent) | Read-only rulings and notes pulled from git in the background |
| Owners | `[[telegram.agent.owner]]` (none, needs the agent) | One person across Telegram and Slack; only owners start tasks and press cards |
| Report back | `[telegram] report_back` (false) | A task started from a chat reports failed / needs attention and a check-only result back to that chat or Slack thread |
| Slack | `[slack] enabled` (false) | Slack DMs and the alerts channel |
| Slack channel mentions | `[slack] mention_channels` (empty) | @mention thread sessions, only in the channels listed (team channels are opt-in, one by one) |
| Watch | `[telegram.watch] enabled` (false), `auto_actions` (empty) | Exception-only task supervision: one message per incident (failed, needs attention, stuck, limit failover, PR ready to merge) with buttons; read-only unless `auto_actions` lists a single infra-flake retry |
| Items | `[telegram.items] enabled` (false) | A small durable list of what the assistant took on: title, what "done" means, status (in progress, waiting, needs you, done, cancelled), linked tasks, pull requests and issues, comments. Kept in the state db of the process that runs the chat bot. `/items`, `/item <n>`, `/done <n>`, `/needs_you <n>` with quick-reply buttons (Telegram and Slack, owner only; Slack words with `[slack] word_commands`), an item for every task started from chat, updated from the task's events (a finish asks "Is this done?" with Done / Not yet), the open items in each chat turn and `ATR: /item` / `/needs_you` lines for the assistant, an **Items** box on the dashboard of the process that runs the bot (the hub page when the bot runs in the hub service), and the `atr doctor` count and last error |
| Automations | `[telegram.automations] enabled` (false) | Reminders: `/remind <when> <text>` (`17:00`, `tomorrow 09:00`, `2026-12-24 09:00`, `in 30m`, in the display time zone), `/automations`, `/automation <n> [cancel]` (Telegram and Slack, owner only; Slack words such as `remind me at 17:00 to …` with `[slack] word_commands`). The notify tick of the process that runs the bot sends each reminder once to the chat or thread that asked, as plain text with no LLM turn (no tokens, no slot). One-shot waits, told once to the chat that asked: `/when task <key>` (from the task's own events) and `/when pr <ref>` (checks green, failed, merged or closed; one `gh pr view` every `pr_check_interval`, default 5m, only while a wait is active). Repeating reminders: `/every <day 09:00 | weekday 09:00 | monday 10:00 | 2h> <text>`, sent by the same tick (once after downtime, never a burst). The assistant may set them with `ATR: /remind …`, `ATR: /every …` and `ATR: /when …` |
| Messages between bots | `[telegram.bot_messages] enabled` (true, but only with two or more `[[telegram.bot]]`), `max_hops` (4), `max_messages` (8) | One bot of the roster asks another a question or hands work over to it (`ATR: /ask`, `/handoff`, `/reply`); the other handles it as a normal turn and both chats show it. A thread stops at its limits. See [CONFIG.md](CONFIG.md#messages-between-bots) |
| Roster page | none: there while the config has a `[[telegram.bot]]` | `/roster` on the dashboard: a read-only card per bot (chats, open items, automations, recent tasks) and the threads between the bots, laid out for a phone. See [CONFIG.md](CONFIG.md#roster-page) |
| Skills | `[telegram.skills] enabled` (false), `dir` (`~/.config/atr/assistant-skills`) | The operator's own markdown how-tos (`<name>.md` or `<name>/SKILL.md`), copied before each chat turn to `knowledge/local-skills/` in the assistant's workspace and listed with their descriptions in the cached prompt prefix; `/skills` and `/skill <name>` (owner only). Read-only: atr never writes the folder |
| Suggestions | `[telegram.suggestions] enabled` (false), `every` (24h), `focus`, `max_turns_per_day` (2) | A periodic read-only pass: one assistant turn in the owner chat suggests at most three next steps from the live status; its reply drives no command. Needs the assistant on; at most `max_turns_per_day` turns a day (the token budget, shown by `atr doctor`); `/suggestions [on\|off\|now\|status]` |
| Model commands | `[telegram] model_commands` (false) | `/model` and `/task_model`: pick the chat's provider/model and a soft default for tasks the chat starts |
| Slack word commands | `[slack] word_commands` (false) | A single command word in a DM or mention ("dashboard") runs that command instead of going to the chat; `drain <worker>` and `undrain <worker>` take their argument |

Isolation: chat work never takes a worktree pool slot (chat sessions are
slot-exempt) and never counts toward a provider's `max_parallel` (a chat turn
waits when real work fills the provider; real work never waits for chat), a
chat turn's provider limit or failure does not degrade the provider for other
tasks, and the shared brain pulls on its own thread with
time limits. A broken outside service (Telegram or Slack unreachable, a shared
brain that cannot be cloned) is logged and never delays a task;
`tests/bot_optional.rs` runs the same task with every feature off and with all
of them on but broken, and expects the same result.

No feature adds a schema migration: settings live in the existing `meta`
table and only when a feature is used, so `atr rollback` is unaffected. Items,
automations and messages between bots are the features with tables of their
own (`items`, `item_links`, `item_comments`; `automations`; `bot_threads`,
`bot_messages`), and they are not a schema step
either: each is created on its first write while its switch is on and never
otherwise, and the schema version (`PRAGMA user_version`) does not change. A
host with them off has the database it had before; an older atr opens a
database that has these tables and never reads them.

Which process owns the items and automations: the one that runs the chat
bot (it also sends the reminders, from its notify tick). In a default
install that is the worker service (`config.toml`, its `state_db`); when the
bot was moved to the hub service (`[telegram]` / `[slack]` on in `hub.toml`)
it is the hub's state db. Switch items and automations on in the same file
as the bot. The
commands are served by that process from its own database, so nothing is
forwarded between the hub and the worker for them.

Settings for each: [CONFIG.md](CONFIG.md#telegram).
