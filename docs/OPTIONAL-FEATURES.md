# Optional chat ("bot") features

atr's core job (intake, scheduling, providers, hub and workers, reviews, the
pull request flow) does not depend on any of these. Each one is off unless its
switch is set, so an upgrade changes nothing for a host that does not turn it
on. With all of them off atr runs exactly as before: no extra background work,
network calls or tokens. `atr doctor` shows them on one line
(`bot features: assistant off, agent off, …`) and warns about a setting that
has no effect (for example a shared brain while the agent is off).

| Feature | Switch (default) | What it adds |
|---|---|---|
| Chat assistant | `[telegram.assistant] enabled` (false) | Free text in an allowed chat is answered by a provider CLI; knowledge pack, read-only `ATR: /diag`, empty-answer and stale-session rules |
| Agent | `[telegram.agent] enabled` (false) | Name and persona, `/whoami`, `/hosts` details, owner identity |
| Memory | `[telegram.agent.memory] enabled` (false, needs the agent) | `MEMORY.md`, `SOUL.md`, topic notes, turn log |
| Shared brain | `[telegram.agent.shared_brain] source` (empty, needs the agent) | Read-only rulings and notes pulled from git in the background |
| Owners | `[[telegram.agent.owner]]` (none, needs the agent) | One person across Telegram and Slack; only owners start tasks and press cards |
| Report back | `[telegram] report_back` (false) | A task started from a chat reports failed / needs attention and a check-only result back to that chat or Slack thread |
| Slack | `[slack] enabled` (false) | Slack DMs, channel @mention threads, alerts channel |

Isolation: chat work never takes a worktree pool slot (chat sessions are
slot-exempt), a chat turn's provider limit or failure does not degrade the
provider for other tasks, and the shared brain pulls on its own thread with
time limits. A broken outside service (Telegram or Slack unreachable, a shared
brain that cannot be cloned) is logged and never delays a task;
`tests/bot_optional.rs` runs the same task with every feature off and with all
of them on but broken, and expects the same result.

No feature adds a database table or migration: settings live in the existing
`meta` table and only when a feature is used, so `atr rollback` is unaffected.

Settings for each: [CONFIG.md](CONFIG.md#telegram).
