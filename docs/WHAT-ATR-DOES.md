# What atr can do for you

atr is one program that runs on your machine (or several machines) and hands
work to the AI coding tools you already pay for: Claude Code, Grok Build,
Cursor, Codex, Antigravity CLI (`agy`), and OpenCode. Each
of these is a **provider**. You give atr a **task** (a request in plain
words, plus an optional folder or GitHub repo), it picks a provider, runs it,
and gives you the result: an answer, a pull request, a comment, a branch.

Each line below is one thing atr does. **On** means it works right after
`atr init` and `atr service install`. **Off** names the setting that turns it
on; everything off stays off until you set it, so an upgrade never switches
one on by itself. Settings live in `~/.config/atr/config.toml` and can be
changed with `atr config set <key> <value>`; the full list is in
[CONFIG.md](CONFIG.md).

## Run tasks

- **Queue a task from the terminal.** `atr add "<what to do>"` runs it with no
  folder, in a plain folder (`--dir`), or in a git repo (`--repo`), where
  atr works in a separate copy of the repo (a **worktree**) so your own
  checkout is never touched. On.
- **Choose what you get back.** A task can end as a reply, a pull request, a
  comment on an issue, a pushed branch, a patch file or a webhook call
  (`--output`), and `--branch` adds commits to an existing pull request. On.
- **Work from GitHub issues.** Add a repo with `atr repos add`, put the label
  `for:atr` on an issue, and atr does the work and opens a pull request; a
  comment on the issue is a follow-up message. Off: turn the GitHub poller on
  with `atr config set github.enabled true` (it needs a GitHub token,
  [GITHUB.md](GITHUB.md)).
- **Split big issues.** A long issue is split into smaller linked tasks first
  (`[planner] mode = "auto"`). On; set `mode = "off"` to stop it.
- **Take work from other places.** Other AI agents can hand atr work over
  **MCP** (a standard way for agents to call tools: `atr mcp` on the same
  machine, or `POST /mcp` with a token from another one), scripts can use the
  HTTP API (`POST /tasks`) or drop a file in an inbox folder, and you can use
  Telegram or Slack. `atr mcp` is on and needs no token; `POST /mcp` and
  `POST /tasks` are on and need the bearer token `atr init` writes; the inbox
  folder is off until you add an inbox source.
- **Chat in the terminal.** A bare `atr` opens a chat with your provider in
  the terminal, and `atr ask "<question>"` answers once and exits (for
  scripts). On; needs no background service.
- **Fall back when a provider runs out.** When one provider hits its usage
  limit, the task moves to the next one in your list and the limited one rests
  until its reset time. On.
- **Pick providers per kind of work.** A label on the task (for example
  `atr:code`) can name its own provider order, keep it to that list only
  (`strict`) and set which kind starts first (`[labels.<name>]`). Off until
  you define a label.
- **Pin a provider or model for one task.** `--provider` is a preference,
  `--model` pins the task to that provider and model with no fallback; GitHub
  labels `provider:<name>` and `model:<id>` do the same. On.
- **Retry hiccups and wait for each other.** Short provider errors (busy,
  rate limited, server errors) are retried with a pause in between, and
  `--after a,b` makes a task wait until tasks `a` and `b` succeed. On.
- **Steer or stop a running task.** `atr submit <key> --body "<message>"` adds
  a message to a task (`--interrupt` redirects it now), `atr cancel` stops one
  and `atr retry` runs it again from a fresh start. On.
- **Run tasks that need a browser or a desktop.** `--needs browser` or
  `--needs desktop` sends a task only to a provider that has one
  ([NEEDS.md](NEEDS.md)). On when you mark a provider with that capability.
- **Run local models.** Through OpenCode, atr can use a model on your own
  machine (Ollama) or other model vendors; a model with no shell access is
  kept to editing files, and atr runs your checks for it when `[verify]` is
  on. Off until you add such a provider (`atr providers add`).
- **Save tokens with the prompt cache.** atr keeps each provider's session and
  resumes it, so the provider can reuse what it already read; `atr usage`
  shows the cache hit rate and tokens saved. On. Keeping a session warm
  between tasks (`[[provider]] keepwarm`) is off.
- **Keep the machine from overloading.** New work waits while the CPU or
  memory is busy, and `[host] max_coding`, `max_testing`, `max_research` and
  `max_total` cap how many tasks of each kind run at once. The load check is
  on; the caps are off (0 means no limit).
- **Remember lessons per repo.** Short notes from earlier runs ("run `npm ci`
  first") are added to the next task in that repo (`atr lessons`). Off:
  `[lessons] enabled = true`.
- **Let tasks on the same repo know about each other.** A running task is told
  when another one changes a file it read, and tasks can message each other
  (`atr message`). Off: `[swarm_awareness] enabled = true`.
- **Compare two providers.** `atr add --compare grok,claude …` runs the same
  task on both and keeps the one that passed your checks with the smallest
  change (`atr compare show`). Off until `[verify]` is on with commands for
  that repo; then per task.
- **Suggest labels for issues.** `atr triage run` asks a model for a label and
  comment suggestion; nothing is posted until you run `atr triage approve`. On,
  when you run it.
- **Try atr beside another runner.** Shadow mode runs the same issues as an
  existing runner without writing to GitHub, and `atr shadow report` compares
  them. Off: `[shadow] enabled = true`.

## Review and prove changes

- **Run your checks after each change.** atr runs your test or build commands
  after the agent finishes and sends failures back for a fix (`[verify]`). Off:
  `[verify] enabled = true` with your `commands`.
- **Protect tests.** With checks on, atr puts back test files the agent changed
  so it cannot pass by weakening tests (`protect_tests`), unless the task is
  labelled `atr:tests-ok`. On when `[verify]` is on.
- **Keep a proof lane from editing source.** A proof run is testing only. After
  a run that succeeded, a tracked change that is not a test file ends
  `needs_attention` (`source_modified`) and cannot pass. A check-only run
  reports `check_only_modified` instead. The head under test is stored when the
  lane starts, and a later start keeps it, so a commit the agent made is not a
  clean tree. The run does not start when the worktree already differs from
  that head. On for every proof lane that
  runs in a git worktree. A directory workspace is not diffed.
- **Have a second model review the diff.** After the work is done, the
  **driver** (the provider atr uses for planning and review: Grok Build when it
  is enabled, else your first enabled provider) reviews the diff and asks for fixes (`[review]`). Off:
  `[review] enabled = true`.
- **Check without changing anything.** `--check-only` (or Telegram `/test`)
  runs a proof: success with no file changes is `checked`, and a run that
  changed files ends `needs_attention` and is not pushed. On.
- **Prove app changes on devices.** A **proof** task runs your Maestro flows on
  an iOS simulator, an Android emulator or a phone against a pull request and
  reports PASS, FLAKY, NOT PROVEN or FAIL ([USE-CASES.md](USE-CASES.md#9-mobile-app-proofs)).
  On per task (`--labels proof`); the repeat runs of touched flows need
  `[proof] app_repos`, and hub proof lanes need the hub's labels.
- **Review pull requests from GitHub.** With hub mode, the label `atr:review`
  on a pull request gets a read-only review from two different tools, posted
  as comments and commit statuses ([hub-and-workers.md](hub-and-workers.md#review-a-pull-request-with-atrreview)).
  Off: `[hub] review_labels`.
- **Say "nothing to do" honestly.** A task that changed nothing, or did not
  deliver what was asked, ends as `needs_attention` with the reason instead of
  an empty pull request. On.

## Spread work across machines

- **One hub, many workers.** A **worker** is a machine that runs tasks; the
  **hub** is the one that picks up labelled GitHub issues and hands each part
  (a **lane**: coding, iOS proof, Android proof, research, review) to a worker
  with room for it ([hub-and-workers.md](hub-and-workers.md)). `atr service
  install` sets up a hub beside the worker with this machine already listed
  as its worker and `atr:go` as the default intake label (a label that is in
  none of `[hub] coding_labels`, `research_labels` or `review_labels` means a
  proof, split into an iOS and an Android run). A hub that never
  ran before starts paused: `ATR_CONFIG=~/.config/atr/hub.toml atr resume`
  starts it, and `atr worker add` adds other machines.
- **Place work by load and fit.** The hub checks each worker's free slots,
  load and memory, its capabilities (for example iOS), working hours for a
  daytime-only worker, and which repos it may take (`[hub.allowed_workers]`). On with the hub.
- **Route by difficulty and quota.** For easy work the hub moves the
  provider named in `[hub.router] spark_provider` (default `spark`, a local
  model) to the front when the task's provider list already has it, skips a
  provider close to its usage limit, and moves a failed task up a tier on
  retry (`[hub.router]`). On with the hub.
- **Recover lost hand-overs.** A worker that does not pick up its lane in time
  loses it to another worker once or has it released (`ack_timeout`, 3
  minutes), and a hand-over still open after `cycle_max_age` (6 hours)
  expires and its labels are cleaned up; the GitHub issue stays open. On with
  the hub; `0` turns either limit off.
- **Drain a machine.** `atr worker drain <name>` stops new work for a worker
  while its running work finishes, and `atr worker undrain` brings it back.
  On with the hub, run on the hub's machine. Doing it from chat is below.
- **One list of classes and repos.** The hub can publish the provider lists
  and repo list so every worker uses the same ones (`[shared_config]`). Off.
- **Upgrade the whole set safely.** `atr upgrade` updates one machine (and
  `atr rollback` undoes it); with `[upgrade] follow_hub = true` a worker
  upgrades itself to the hub's version when idle, one worker at a time. Manual
  upgrade on; following the hub off.
- **Send stuck work back to its owner.** A `needs_attention` task can go to
  the agent that owns its repo (`[[repo]] owner`). Off.

## Stay informed

- **Dashboard.** `atr ui` opens a read-only web page (view controls only) with running, queued and
  finished tasks, usage, cost and tokens saved; with a hub it shows every
  machine with a plain "All good / Needs attention / Down" line. On (local
  only; [REMOTE-ACCESS.md](REMOTE-ACCESS.md) to see it from other devices).
- **Status in the terminal.** `atr status`, `atr tasks <key>`, `atr logs` and
  `atr slots` show what runs, why something waits and what a task did. On.
- **Usage and cost.** `atr usage` shows tokens, cost and cache use per provider
  and per day (24 hours, 7 days, 30 days or dates), and `atr usage --plan` reads
  how much of each plan's limit is left. On.
- **Telegram and Slack alerts.** Task events (done, failed, needs attention)
  go to your chat or a Slack channel, filtered by `events`. Off until set up
  (`atr telegram setup`, `[slack] enabled = true`).
- **Other notifications.** A shell hook (`[notify] command`) or Agent Tincan
  pings to an owning agent (`[notify.tincan]`) get the same events. Off.
- **Watch.** In chat, `/watch on` sends one short message per problem (failed,
  stuck, limit, a pull request ready to merge) with Retry, Switch provider,
  Cancel and Show log buttons (`[telegram.watch]`). Off.

## Control from chat

- **Telegram bot.** In an allowed private chat you can add tasks (`/add`,
  `/code`, `/test`), check them (`/status`, `/tasks`, `/task`, `/diff`,
  `/usage`), and retry, cancel, pause intake or change settings; every change
  asks you to Confirm first. Off until `atr telegram setup`.
- **Slack.** The same commands and assistant in Slack direct messages, and
  in threads of the channels you list (`mention_channels`). Off:
  `[slack] enabled = true`.
- **Chat assistant.** Plain sentences in chat are answered by one of your
  providers, which can only suggest commands for you to confirm
  (`[telegram.assistant] enabled = true`). Off.
- **Agent persona, memory and owners.** A name, remembered facts
  (`/remember`), read-only shared notes from a git repo, and a list of people
  who may start tasks (`[telegram.agent]`). Off.
- **Report back.** A task started from chat reports its failure or check
  result in the same chat or thread (`[telegram] report_back`). Off.
- **Pick models from chat.** `/model` and `/task_model` set the chat's own
  provider and a default for tasks it starts (`[telegram] model_commands`). Off.
- **Run hub commands from chat.** `/hosts`, `/drain`, `/undrain`
  and `/hub cycles` show and change the hub from chat. After `atr service
  install` the bot runs in the worker service and the hub in another one, so
  this needs a shared command key: one key file named in both
  `[hub] command_token_file` (in `hub.toml`) and `[hub_report]
  command_token_file` (in the worker's `config.toml`). Off until set: without
  it `/hosts` and `/hub cycles` show only the bot's own machine with a note,
  and `/drain` and `/undrain` say they changed nothing. A bot you move into
  the hub service (`[telegram] enabled = true` in `hub.toml`, off in
  `config.toml`) needs no key for these, and hands task commands to the
  workers with the same key in `[hub] command_token_file`.
- **Alerts from the hub's bot.** When the bot runs in the hub service, a
  worker with no bot of its own sends its task alerts through the hub. Off
  until you move the bot to the hub.
- **Items.** The assistant keeps a short list of what it took on for you:
  `/items`, `/item <n>`, `/done <n>` and `/needs_you <n>` (a question with
  quick-reply buttons), owner only, in Telegram and Slack. Off:
  `[telegram.items] enabled = true`, in the same file as the bot.

What each chat feature needs: [OPTIONAL-FEATURES.md](OPTIONAL-FEATURES.md).

## Keep it healthy

- **Doctor.** `atr doctor` prints one ok, warn or FAIL line per check (tools,
  sign-ins, GitHub token and its expiry, chat, disk, stuck work) with a fix. On.
- **Self-heal.** After a crash or restart atr picks up interrupted runs once,
  and cleans up leftovers (`[selfheal]`, `[restart] resume`). On.
- **Self-check.** Every 10 minutes atr looks for stuck work and fixes what is
  safe, such as resuming a run that stopped making progress (`[selfcheck]`). On.
- **Disk cleanup.** A daily cleanup removes old worktrees and logs but never
  work that was not delivered (`[gc]`, `atr gc --dry-run`). On, at 03:00.
- **Pause intake.** `atr pause` and `atr resume` (or `/pause`, `/resume`) stop
  and start picking up new work; running work goes on. On.
- **GitHub tokens per owner.** Separate tokens for repos of different owners,
  with warnings before one expires (`atr github token`). On when you add them.
- **Start over.** `atr rollback` restores the previous version, and `atr reset`
  removes atr's service, config, data and skills. On.

## Where to go next

- Install and first steps: [README](../README.md), [INSTALL.md](INSTALL.md). Index of every doc: [README](README.md). Terms: [GLOSSARY.md](GLOSSARY.md).
- Every command and the Telegram equivalents: [USAGE.md](USAGE.md).
- Real setups, step by step: [USE-CASES.md](USE-CASES.md).
- Every setting: [CONFIG.md](CONFIG.md). Problems: [TROUBLESHOOTING.md](TROUBLESHOOTING.md).
