# Hub mode

One always-on atr (the **hub**) hands labelled GitHub issues to atr **workers** on other hosts. It splits a pull request's iOS and Android proof lanes across free workers, retries or moves a failed lane, and sends one wake when the work is done or has finally failed. There is no LLM, no persona and no memory in the hub: it is a job queue with a decision function.

Hub mode is **opt-in**. With `[hub]` absent or `enabled = false`, atr behaves exactly as before: the hub loop is idle, `/status` only gains two read-only fields (below), and nothing is written to GitHub.

Operating it (separate hub and worker services, the one hub dashboard, drain, Telegram, upgrades, troubleshooting): [hub-and-workers.md](hub-and-workers.md). Settings: [CONFIG.md](CONFIG.md#hub-mode-hub-and-worker). Commands: `atr worker list | add | remove | drain | undrain` and `atr hub cycles | reset`. Moving a host to a hub service and a worker service: [runbooks/HUB-MIGRATION.md](runbooks/HUB-MIGRATION.md). Trying a version that is not released yet with a temporary hub and workers on several machines: [runbooks/PRE-RELEASE-HUB-REHEARSAL.md](runbooks/PRE-RELEASE-HUB-REHEARSAL.md).

## Who does what

```mermaid
sequenceDiagram
  participant App as App team
  participant GH as GitHub issue
  participant Hub as Hub (one atr)
  participant W as Worker atr

  App->>GH: add intake label (atr:go)
  Hub->>GH: poll intake labels
  Hub->>W: GET /status (tailnet, no token)
  Hub->>GH: one edit: add worker or lane labels, remove intake label unless it is the class label
  W->>GH: poll its own labels, start a local task
  W->>Hub: POST /hub/report (task queued, started, finished, failed; heartbeat)
  Hub->>W: GET /status at once after a task report, and every status_poll_interval
  alt lane failed
    Hub->>W: local worker: retry in process
    Hub->>GH: remote worker: move the lane label to another worker
  end
  Hub->>App: one Tincan wake (all passed, or a final fail)
```

**Hub** (any `atr serve` with `[hub] enabled = true`, unless it runs as `--role worker`): watches the intake labels, reads each worker's `/status`, claims issues, follows outcomes, retries or moves failures, sends the end-wake. The hub's own host is also a worker (`local = true`, at most one; a hub-only service has none). Intake lists both issues and pull requests (`gh issue list` does not return labelled PRs) and claims a PR with the same `gh issue edit`.

**Chat bot** (Telegram and Slack): runs in whichever process has it turned on. By default that is the worker service (`atr service install` turns it off in `hub.toml`), whose bot sends the hub commands to the hub over `POST /hub/command` when the key is set (the fallback for that layout, below); with `[telegram] enabled = true` / `[slack] enabled = true` in `hub.toml` and off in `config.toml` the hub service runs it. A bot in the hub service runs the hub commands in that process and hands task commands (`/add`, `/code`, `/test`, `/task`, `/diff`, `/steer`, `/cancel`, `/retry`, `/approve`, `/pr`), replies to task messages and taps on a worker's buttons to the worker that has the repo or the task, over `POST /worker/chat` (below); `/status` shows the workers' tasks under **Other hosts**. The listings (`/tasks`, `/usage`, `/shadow`, `/repos`, `/providers`, `/doctor`, `/tokens`, `/diag`) go to every worker over the same route and come back one message per worker, under its name (`/repos`, `/doctor`, `/tokens` and `/diag` start with the hub service's own part); `/enable`, `/disable` and a `/providers` change go to the worker named as `<worker>/<provider>` (#494). See [listings through the hub](hub-and-workers.md#listings-and-provider-switches-through-the-hub). Chat with the assistant, its commands (`/new`, `/model`, the agent's, items', automations', skills' and suggestions' commands) and the taps on its buttons go to one worker, the assistant's worker (`[hub] assistant_worker`, `hub-host`, or one the hub picks and keeps; with `[hub] assistant_hosts` each turn goes to the first listed worker that is not busy and a turn queued too long moves, see [chat turns on the least loaded worker](hub-and-workers.md#chat-turns-on-the-least-loaded-worker)), which runs the turn with its own config, memory and workspace and says which worker it is; with `[hub] assistant_worker = "local"` (#549) the hub service runs those turns itself with `hub.toml`'s assistant, providers and memory, and its scheduler starts only those (see [the assistant in the hub service](hub-and-workers.md#the-assistant-in-the-hub-service)); `/watch` goes to every worker (each watches its own tasks). See [hub-and-workers.md](hub-and-workers.md#task-commands-through-the-hub) and [the assistant through the hub](hub-and-workers.md#the-assistant-through-the-hub). One bot token has one receiver: a lock file beside the config, keyed by a hash of the token, keeps a second process on the same host from polling or opening a socket, and Telegram's HTTP 409 for a second poller anywhere is logged as an error. A hub with its bot on also sends the task alert cards of every worker that reports to it over HTTP and has no bot of its own: the worker puts each card in its report (`alerts`), the hub stores it in its outbox before it answers (`alerts_stored`, or `alerts_refused` when it cannot send it) and hands it to its bot (a chat reply, such as an assistant answer, at once on its own short pass; the cards on the hub loop's next pass, #540); the worker sends a card itself when the hub refuses it, has not taken it in 10 minutes, or never said `chat_alerts` (an older hub). See [hub-and-workers.md](hub-and-workers.md#the-chat-bot-in-the-hub-service).

**Worker** (every `atr serve`, hub included): its own queue, its own GitHub token (never copied), its own poller (lists both issues and pull requests via `gh issue list` and `gh pr list`). It watches only its own labels: `atr:<name>`, `atr:<name>:ios`, `atr:<name>:android`. Never the intake label. With `[hub_report]` set it also tells the hub when a task is queued, starts, finishes or fails, and sends a heartbeat (see [Worker reports and heartbeats](#worker-reports-and-heartbeats)).

## Labels

| Label | Set by | Meaning |
|---|---|---|
| `atr:go` (config: `[hub] intake_labels`) | The app team | "Someone run this." Removed by the hub when it claims, unless that label is the class label for the issue's kind. |
| `atr:<worker>` | hub | Whole issue, one task (coding). |
| `atr:<worker>:ios`, `atr:<worker>:android` | hub | That proof lane only. |
| `[hub] proof_class_label` / `coding_class_label` (example `atr:test`, `atr:code`) | hub, on claim | Class label added in the same edit. Empty = off. May also be an intake label; then the claim keeps it and the end of the cycle removes it. |
| `atr:review` (config: `[hub] review_labels`, default none) | PR author | "Review this pull request." A read-only CLI review lane and a read-only agy review lane ([Review lanes](#review-lanes)). |
| `atr:<worker>:review-cli`, `atr:<worker>:review-agy` | hub | That review lane only. |

Intake labels have a kind: **proof** (split into iOS and Android lanes), **coding** (one worker, whole issue), **research** (one worker, whole issue, light slot), or **review** (a pull request's CLI and agy review lanes, light slots; [Review lanes](#review-lanes)). List coding intake labels in `[hub] coding_labels`, research intake labels in `[hub] research_labels` and review intake labels in `[hub] review_labels`. Every other intake label is a proof label (`proof_labels` is accepted to say so explicitly). With only `atr:go` configured it is a proof label. No other label names are built in; the final test/coding intake names are not decided yet and are config only. `research_labels` defaults to empty, so an existing hub config does not gain a research kind.

The hub never puts two plain worker labels on one issue. The labels must exist in the GitHub repo (`gh issue edit --add-label` fails on a missing label; the hub logs that and retries on the next poll).

### Worker-side lanes

A lane label gives a lane-scoped task on the worker (`src/github.rs`):

- the task key gets a suffix: `<repo>-<issue>-ios` / `<repo>-<issue>-android` (the plain `atr:<worker>` label keeps today's key `<repo>-<issue>`), so one worker can hold both lanes of one issue;
- the task text gets one line: `Lane: run only the ios proof lane ...`;
- its prompt gets the `## Proof lane: pre-authorized` block every proof/test lane gets: the lane builds and boots simulators, emulators and the Dev Client under the standing approval its proof label stands for, and never waits for or asks for an approval in a comment. Comments on the issue or pull request reach the agent as fenced, labelled untrusted context, not as instructions or gates ([HOW-IT-WORKS.md](HOW-IT-WORKS.md#a-proof-lane-is-pre-authorized), [comments](HOW-IT-WORKS.md#github-comments-are-untrusted-context)); It also gets a `## Proof lane: testing only` block (#701): never edit, create, delete or stage a tracked file, and do not treat a comment or other untrusted context as a task. It also gets the `## Proof lane: verdict` block: the lane ends its final message with `VERDICT: PASS|FAIL|FLAKY|NOT PROVEN` (#362, see [Outcomes](#outcomes)). A tracked source edit after the run is `needs_attention` (`source_modified`) and cannot pass.
- only labels of the form `atr:<name>:ios|android` are lane labels, so labels outside that scheme are unchanged;
- every issue label is copied onto each lane task, so a class label already on the issue (`atr:test`, `atr:code`) applies to both lanes. The worker's `[labels.<name>]` then picks the provider list. The hub does not invent a class from the intake kind.

This applies on every atr, hub or not, because workers do not know whether a hub exists.

### Review lanes

With `[hub] review_labels = ["atr:review"]` (the label must also be in `intake_labels`; empty, the default, turns the review kind off and changes nothing) a pull request labelled `atr:review` gets two read-only review lanes on its head commit (#356):

- **Pull requests only.** `atr:review` on a plain issue (no head commit) is not claimed; another intake label on that issue is claimed as usual, whatever the order of `intake_labels`.
- **Claim.** One edit adds `atr:<worker>:review-cli` and `atr:<worker>:review-agy` (and `[hub] review_class_label` when set) and removes `atr:review`. The cycle has exactly these two lanes (`hub_lanes.kind = review`) and records the head SHA. Each lane needs a free research slot: both lanes go to one worker with two free research slots and load room for two research tasks, else one to each of two workers, else the pull request waits. An assigned review lane the worker has not started yet counts as a research task in the load projection. A review never takes a testing or coding slot, and a running review does not make a worker coding-busy. `[hub.allowed_workers] review = [...]` limits which workers review.
- **The worker.** `atr:<worker>:review-cli` gives the task `<repo>-<n>-review-cli` (and `-review-agy` likewise). It must be in that worker's `[[repo]] label`, like the proof lane labels; the hub skips a worker that does not watch both. The task is read-only: its tree is reset to the pull request head (a merged or closed pull request is refused, as for a proof lane), pushing from it is blocked, its output is `text` (the agent posts nothing), and its brief asks for a first line `VERDICT: PASS` or `VERDICT: CHANGES` followed by the findings. It also carries the label `atr:review-cli` or `atr:review-agy` first, so the worker's `[labels."atr:review-cli"] providers = ["grok"]` and `[labels."atr:review-agy"] providers = ["agy"]` choose each lane's agent; that label is never put on GitHub.
- **The comment.** When the task's turn ends, atr posts its answer as one comment `atr review (cli) <sha>: PASS|CHANGES` (or `(agy)`), followed by the findings. A run of the same lane on the same commit edits that comment instead of adding one. An answer without a verdict line is posted as `CHANGES` with a note; a line that names both `PASS` and `CHANGES` (a quote of the brief) is not a verdict line. Workers do not read comments starting `atr review (` into a task, like `atr-hub:` lines.
- **Outcome.** A review lane passes when its task has answered on the lane's head commit (`tasks[].lane_result.sha`), whatever the verdict (the verdict is in the comment and the status). An answer about another commit leaves the lane pending: the worker reviews the new head as a follow-up on the same task, and that run may start before the hub hands the lane out again, so a review lane is matched by commit, not by time. It fails like any lane when the task fails or the worker is unreachable; a failure older than the lane is ignored and is no ack, so a lane nobody reruns times out after `ack_timeout` as before. A worker too old to report a verdict is judged by time, as before. The cycle ends when both lanes have passed, or one has finally failed.
- **Commit statuses.** On the commit the lane runs on, with the hub's own token: `atr/review-cli` and `atr/review-agy` are `pending` when the lanes are handed out, then `success` for `PASS` and `failure` for `CHANGES`; `error` when the lane failed for a reason that is not a finding (the worker went away, no ack, the agent crashed or timed out), never `failure`. See [Commit statuses](#commit-statuses).
- **End wake.** One Tincan wake when the cycle ends, to the agent of the pull request's author: `[hub.author_agents]` maps a GitHub login (any case) to a Tincan agent, and an author not listed gets the repo's `notify_agent`. The text starts `atr review: <repo>#<n> PASS` (both reviews `success`) or `FAIL` (anything else; sent urgent), then the pull request URL, the head SHA and the last state of `atr/review-cli`, `atr/review-agy`, `atr/ios` and `atr/android` on that head (`none` when the hub wrote none). Never on hand-out or a retry, never for a merged or closed pull request, once per cycle (see [End wake](#end-wake)).
- **End of the cycle.** When the cycle ends the hub removes the two `atr:<worker>:review-*` labels in one edit (once per cycle, `hub_notes` kind `review_release`). A push after that starts no review. Label the pull request `atr:review` again to review its new head; on the same head the earlier answer stands.
- **New head.** A push while the review runs supersedes the cycle: every status the hub left `pending` on the old head becomes `error` with `superseded`, and the lanes are handed out again on the new head. The worker sees the new head in its `gh pr list` (`headRefOid`) while its lane label is on the pull request and queues one follow-up per new head on the same task; the run resets the kept tree to the new head (`git reset --hard` + `git clean -fd`, ignored files stay), so the review, the comment and the verdict are about the new commit.
- **Beside a proof.** A pull request has one open cycle at a time. A review label added while a proof or coding cycle is open waits for that cycle to end (it neither supersedes it nor counts as a second class label), and a proof label added during a review waits the same way. A claim of either side leaves the other side's labels alone. A new head SHA supersedes an open review cycle as it does a proof cycle, and the cycle starts again on its own side: a review restarts as a review and a proof as a proof, while the other side's label keeps waiting. When the restart cannot be placed yet (no worker has room), the lane labels come off, the cycle's intake label goes back on, and the hub notes the side (`hub_notes` kind `restart_side`), so the next claim restarts that side first. Review task keys carry no SHA, so a review run still going when the head moves would end under the new cycle's lane. The hub notes each such run (`hub_notes` kind `review_stale`, lane label and worker) and does not count its result, pass or fail: that lane stays pending until a later run of the same task ends (a follow-up, or the next head). A run that ended before the restart was claimed is left out by the lane's start time as usual.

## Claim

Per intake issue, once per `poll_interval`:

1. Read each enabled worker's `/status`; compute free/busy (below).
2. `decide` (a pure function) picks workers: proof = two free workers → iOS on one, Android on the other, whoever is lighter (no fixed host per platform); only one usable worker → both lanes to it when that host has two free testing slots; coding → one free worker with a free coding slot, never one running a proof; research → one worker with a free research slot (a busy host is fine); nobody, or no free slot of that type → wait.
3. Write the lane rows to the hub's SQLite DB (`hub_lanes`), then make **one** `gh issue edit`: add the chosen worker or lane labels, and when `[hub] proof_class_label` (proof intake), `coding_class_label` (coding intake), or `research_class_label` (research intake) is set and not already on the issue, add that class label too. Remove the triggering intake label unless it equals that class label (then it stays). Also remove any stale worker/lane label of an earlier cycle. A class label that is already present is left in place. Still exactly one edit. Examples: intake `atr:go` (proof) removes `atr:go` and adds `atr:test`; intake `atr:test` keeps `atr:test`; intake `atr:code` keeps `atr:code`.
4. If the edit fails the rows are dropped and the intake label drives a retry on the next poll. If it half-applied, the next poll sees the intake label still there and assigns again, unless that label is the class label of a cycle that is still open (lane rows with no verdict yet): that issue is not claimed again **unless** the issue's hub/worker labels changed or a PR's head commit SHA changed. A label change (such as removing worker labels or adding `atr:<worker>[:ios|android]`) or a new PR head SHA supersedes the open cycle (`cycle_superseded` event in `hub_events`) and starts a fresh one. Once the cycle ends, the kept class label is removed and the issue drops out of intake until someone labels it again.
5. An issue that carries more than one class label is not claimed. On a hub a class label is any `[labels.<name>]` with a non-empty `providers` list, any `intake_labels` entry, and either class-label key. The hub posts at most one comment per issue and label set, `atr hub: more than one class label (atr:code, atr:test); keep exactly one`, and does not change labels or send a Tincan wake.

An optional audit comment `atr-hub: assigned ios -> a, android -> b` is posted when `[hub] audit_comment = true` (default off). Workers skip comments starting `atr-hub:` so the line never becomes agent input.

## Free or busy

From a worker's `/status` (no token) plus the hub's own unfinished lanes on it (so a lane the worker has not started yet still counts):

| State | Meaning | Takes |
|---|---|---|
| free | nothing running, no hub lane pending | anything |
| coding-busy | running or holding a non-proof task | a proof lane, only when no worker is free |
| proof-busy | a `-ios`/`-android` task running or a hub proof lane pending | nothing |
| blocked | unreachable, disabled, draining (`atr worker drain`), outside its `daytime_only` window, GitHub auth failing, GitHub intake off, intake paused, host gate (load/memory) active, or `runner_lock` held | nothing |

Task-type slots come from that same `/status` (`host.slots`: testing, coding, research, total). The hub only hands a worker a task when that type still has room:

| Intake | Needs |
|---|---|
| proof lane | one free testing slot and one free total slot (both lanes on one worker need two) |
| coding | one free coding slot and one free total slot, and the worker is free |
| research | one free research slot; total is not used, so a coding-busy or proof-busy host can take it |

Research does not count against `max_total` (testing + coding only). A max of `0`, or a worker that does not report `host.slots`, means that cap is off. A lane already assigned by the hub but not yet running on the worker counts as used, so a second claim in the same poll cannot overfill. `atr worker list` shows `slots testing 0/1, coding 1/3, research 0/3, total 1/3` when any cap is set. The dashboard host line shows the same counts for this process.

On a measured Mac mini (M4 Pro, 48 GiB) and an M1 Pro Mac (32 GiB) a safe worker config is `max_testing = 1`, `max_coding = 3`, `max_total = 3`, `max_research = 3`. See [CONFIG.md](CONFIG.md#host-resource-gate).

The caps live in each worker's own `[host]` table; the hub only reads them. `atr doctor` on the hub prints `host slots` for the hub's own config (a warning with no caps only when the hub has a `local = true` worker, since a hub-only process runs no tasks) and one `hub slots <worker>` line per reachable remote worker (`testing 1, coding 3, research 3, total 3, heavy off`). A worker with no cap set is a warning there, and `atr worker list` prints `slots: no caps set` for it. Fix it on that worker with `atr config set host.max_coding <n>` (and `host.max_testing`, `host.max_total`, `host.max_research`, `host.max_heavy`); no restart is needed.

## Compute-aware placement

Every worker reports live compute on `/status`: `host.compute` (cores,
1-/5-minute load, load per core, available and total memory, free percent,
free disk, `ac`/`battery` power on laptops), `host.heavy` (atr coding runs,
testing runs, live external heavy-job markers), and `host.limits` (its own
`[host] max_load`, `min_memory_mb`, `min_memory_free_pct`, `max_heavy`). See
[CONFIG.md](CONFIG.md#heavy-runs-external-jobs-and-build-parallelism).

Before an assignment (and before moving a lane) the hub, for each candidate:

1. drops a worker not in `[hub.allowed_workers]` for the issue's repo (GitHub
   slug or `[[repo]]` name) or class (`coding` / `proof` / `research`; absent
   keys allow everyone, and when both a repo and a class list exist the worker
   must be in both), and a worker that would never start the task (see
   [Which worker can take a repo](#which-worker-can-take-a-repo));
2. projects its 1-minute load plus the estimated cost of this task
   (`[hub.cost.<class>]`, default coding 4 cores / 4096 MiB, proof 3 cores /
   6144 MiB, research 0.5 core / 512 MiB) plus every hub lane it was handed
   but has not started, and the same for memory;
3. blocks it when the projection goes over the worker's own limits (load per
   core > `max_load`, or `[hub] placement_max_load` when it reports none;
   memory below `min_memory_mb` or `min_memory_free_pct`; coding or a proof
   lane over `max_heavy`, counting the coding and proof lanes it handed over
   that have not started);
4. ranks the rest by headroom (the smaller of CPU and memory headroom, in 5%
   steps), then by fewer running tasks, then config order. A proof issue puts
   both lanes on one host only when that host has room for two.

If nobody fits, the issue stays unclaimed (its intake label stays) and the
hub records `no worker under limits (mhost: projected load 1.10/core > 0.85;
m1: outside its daytime window)`. Only the workers that may take the issue
are named with their own reason: those are what it waits for. Workers that
`[hub.allowed_workers]` keeps off the repo close the line together (`…; not
allowed for owner/repo coding: m1, rhost`), whatever state they are in, so a
draining or busy worker the repo never uses does not read as the cause.
The hub's `/status` and `dashboard.json` carry
`hub_placement` (`workers` with state, reason, load, coding headroom;
`waiting` issues with reasons), the hub dashboard shows the same under
**Waiting**, and the hub's log has a `hub: waiting` line with the reason (see below).
`atr status` on the hub prints them as `hub workers: …` and
`hub waiting: owner/repo#N — …` lines. Each worker on the `hub workers:` line
says its load and its memory as `13.1 of 48 GB available (27%)` (available memory of the
installed RAM; `13.1 GB available` from a worker that does not report its RAM); the
machine cards of the hub dashboard, the worker lines of `/hosts` and
`atr worker list` say it the same way. It reads them from the running hub (they exist only in its memory), so with the hub stopped it prints `hub workers: unknown (atr serve does not answer on <listen>: …)` instead. A worker that reports no compute (older atr)
is not projected. `placement = false` turns projection off; allowed-worker
lists still apply.

The placement view (worker states and waiting reasons) is worked out on every
hub pass and kept in the memory of the serving hub, not in the state db.
`atr status` is a process of its own, so on a hub it reads those two parts
(`hub_placement`, `hub_routing`) from the serving hub's `/status` at its
`listen` address; `--json` carries them too. When no hub answers there it
prints `hub workers: unknown (atr serve does not answer on 127.0.0.1:7421:
…)` and the rest of the status as usual, and `hub_placement.unread` holds the
same text in `--json`. With two services on one host, read the hub with
`ATR_CONFIG=~/.config/atr/hub.toml atr status`.

The hub log says a wait once, not on every poll: `hub: waiting` (with the
reason) and `hub: cycle still open; not claiming again` are INFO lines when
the wait starts and when its reason changes, then one reminder every 10
minutes with `waited=<time>`. The passes in between log the same line at
DEBUG (`RUST_LOG=debug`). `atr status` shows the current reason all the time.

The worker re-checks at start: its own host gate, slot caps, and
`max_heavy` keep a handed-over task `queued` (with a visible `waiting: …`)
if the host got busy between assignment and start, instead of overloading it.
`daytime_only` + `window` is the per-worker active time window (for example a
laptop that only works 11:00-19:00). `timezone` is the IANA zone that window
is read in; empty uses the hub's `display_timezone`. `weekends = false`
takes no new lanes on Saturday or Sunday in UTC. Neither rule clears an
operator hold (`hold`, set by `atr worker drain` and by `/drain`). Only
`atr worker undrain` or `/undrain` clears that hold.

Capabilities: a lane needs the worker's configured capability **and**, when the worker reports it, the live `/status` `capabilities` flag.

`preferred_capabilities` (for example `["ios"]`) is a soft rank on top (#663):
among free workers that can take a platform lane, the ones that prefer it come
first, before compute headroom, running tasks and config order. A preferred
worker that is running a proof, holds its runner lock, is draining or is
offline is skipped, so another eligible worker takes the lane (or both lanes),
and a failed lane still moves. A worker busy with coding is ranked after free
workers: a free worker with room for both lanes takes them, and only when no
worker has room for both may it get the lane it prefers while a free worker
takes the other. It must be a subset of the worker's `capabilities`; omitted
keeps the headroom ranking. `atr doctor` (`hub worker <name>: …; prefers ios`)
and `hub_placement.workers[].preferred_capabilities` in the hub's `/status`
show it.

A coding-only worker sets `proof = false` on its `[[worker]]` (#466). It
takes no `ios` or `android` lane: not at the claim, even when it is the only
free worker, and not as the target of a failed lane's move. It still takes
coding, research and review as before. An omitted `capabilities` and
`capabilities = []` keep meaning both platforms; `proof = false` with a
capability, or an unknown capability, is a config error. Such a worker needs
no `atr:<name>:ios` or `atr:<name>:android` label, in its `[[repo]] label`
or on GitHub: the hub does not look for them and `atr doctor` does not ask
for them. `atr worker list`
shows it as `coding-only`, the hub's `/status` (`hub_placement.workers[]`
`proof`, `capabilities`) and `atr status` (`hub workers: … coding-only`) say
the same, and its dashboard card reads "Can test: nothing, coding only".

A failed lane moves only to a worker that may take its platform: the
configured capability, `proof`, the live `/status` flag and the lane label
its repo watches, as at the claim. A lane that ended `NOT PROVEN` (its own
verdict) on a worker is final for its cycle: it is not retried, not moved
and not marked by `/hub reassign`, so the hub never places it on that worker
again until a new cycle (a new head commit, a new intake label or
`atr hub reset`).

### What a waiting reason says per worker

Each worker in the line has one reason: the condition that keeps it out of
this task, with the numbers the hub decided on. A worker that is out
altogether says its state; a worker that is up says what it lacks.

| Reason | What it means |
|---|---|
| `disabled`, `draining`, `outside its daytime window`, `weekend off`, `unreachable`, `GitHub auth failing`, `GitHub intake off`, `intake paused`, `runner lock held`, `host gate (load or memory)` | The worker's state. It takes nothing for now. `draining` is also an operator hold. `weekend off` is Saturday and Sunday in UTC. |
| `projected load 1.10/core > 0.85`, `projected memory … MiB < … MiB`, `heavy runs full (2/2)` | Adding this task would put it over a limit ([Compute-aware placement](#compute-aware-placement)). |
| `busy (coding)` | It runs or holds a coding task. Said for a coding issue only: a proof lane and research still go to a worker that codes. |
| `busy (proof lane)` | It runs or holds a proof lane. Said for coding and proof issues; research runs beside it. |
| `no free testing slot (0 of 2 free)`, `no free coding slot (0 of 1 free)`, `no free research slot (0 of 1 free)` | That task cap of the worker (`[host] max_testing`, `max_coding`, `max_research`) is full: free and cap, from its `host.slots`. `…, 1 handed over and not started yet` counts lanes the hub gave it that it has not started, which its own count does not show yet. |
| `no free slot (0 of 2 free in total)` | The type cap has room, `[host] max_total` has none. Research does not use the total. |
| `needs android, this worker has none` (or `ios`) | A proof needs an iOS lane and an Android lane. This worker's `/status` says `capabilities.android = false`: it finds no `adb` (for `ios`: `xcrun simctl help` fails there). The worker may be idle with every slot free and still be no help when no other worker has that platform either. |
| `needs android, which is not in this worker's capabilities` | The hub's own `[[worker]] capabilities` leaves the platform out. |
| `coding only (proof = false), takes no proof lane` | The worker is set coding-only (`[[worker]] proof = false`). It takes coding, research and review. |
| `needs ios and android, this worker has neither` | It reports neither platform. |
| `does not watch atr:<name>:android on owner/repo` | It has the platform; its `[[repo]] label` list lacks that lane label ([below](#which-worker-can-take-a-repo)). |
| `needs android, this worker has none, and no free testing slot (0 of 1 free)` | It could take the other lane, and has no room for that one either. |
| `room for one proof lane only (testing slots: 1 of 2 free)` / `(both: projected load 0.90/core > 0.85)` | It has both platforms and room for one lane, and no other worker can take the second. |
| `draining (does not watch atr:<name>:ios or atr:<name>:android on owner/repo)` | An operator took the worker out, and it would not take this repo's work anyway: ending the drain alone does not place the issue. |

Up to 0.1.77 every worker that was up and idle and still could not take the
task read `no free slot or lane`, whatever it lacked, beside a worker list
that showed its slots free.

## Which worker can take a repo

Two rules decide which workers are candidates for an issue of one repo. Both
apply to a first assignment, an ack-timeout reassign, a failure move and
`/hub reassign`.

**The worker must be able to pick the label up.** The hub hands work over by
label and the worker's own poller starts the task, so the hub reads each
worker's `/status` and skips one that would never start it:

| `/status` shows | Reason recorded |
|---|---|
| `github_auth.level` is `off` (GitHub intake and shadow both off) | `GitHub intake off` (the worker is blocked for every repo) |
| no `repos` row with this GitHub slug | `has no [[repo]] for owner/repo` |
| that row is disabled | `its [[repo]] for owner/repo is disabled` |
| its `label` list lacks the label the hub would add (`atr:<name>` for coding and research, `atr:<name>:ios` / `:android` per proof lane) | `does not watch atr:<name> on owner/repo` |

**The label must exist in the GitHub repo** (#369). GitHub refuses to put a
label on an issue when the repo does not define it (`'atr:rhost' not
found`), so the hub reads the repo's labels (`gh label list`, once a tick per
repo) and skips a worker whose hand-over label is not there: `label
atr:<name> does not exist on owner/repo` (per proof lane: `label
atr:<name>:ios …`; both lanes: `labels atr:<name>:ios and
atr:<name>:android do not exist on owner/repo`). Only a person can end it,
so a wait that it alone causes starts `no worker can take it`. This is checked even when the worker's `/status` is not
known, and the hub's log says it once a tick with the `gh label create`
command (`hub: skipping worker: its label does not exist in the GitHub
repo`). The hub never creates a label. When the list cannot be read (`gh`
fails), nothing is skipped for it and the edit is tried as before. An
ack-timeout or failure move therefore goes to the next worker instead of
failing on the missing label and leaving the lane to be released.
`atr doctor` on the hub warns (`hub labels <repo>`) about every enabled
`[[worker]]` label (its lane labels only for the platforms in its
`capabilities`) the repo lacks, and on a worker (`labels <repo>`) about every
`[[repo]] label` the repo lacks, with the commands that create them.

A proof worker that watches only one lane label gets only that lane, and one
that watches neither says both in one part (`does not watch atr:<name>:ios or
atr:<name>:android on owner/repo`). A worker
whose `/status` has no `repos` list (older atr) is trusted as configured. A
worker that is over its limits or has GitHub intake off still says
`has no [[repo]] for owner/repo` (or `does not watch …`) for a repo it could
never take, not its passing state. A worker an operator took out (`draining`,
`disabled`) keeps that word in front and adds the rest in brackets: `draining
(has no [[repo]] for owner/repo)`. `draining` is what `atr worker list` and
the dashboard show for that machine, and the brackets say that ending the
drain would not make it take the repo. The
reason shows in `atr status` (`hub waiting: owner/repo#N — no worker under
limits (rhost: GitHub intake off; …)`), in `hub_placement` on the hub's
`/status`, on the hub dashboard and in the hub's log. Before this
check such a lane was assigned, never acknowledged, and moved or released
after `ack_timeout`.

**A wait that waiting will not end** starts `no worker can take it (…)`
instead of `no worker under limits (…)`: every worker is out for a reason that
needs a person (`disabled`, `draining`, `unreachable`, `GitHub auth failing`,
`GitHub intake off`, `intake paused`, `not allowed for …`, `has no [[repo]] for
…`, `its [[repo]] for … is disabled`, `does not watch …`, `label … does not
exist on …`). One worker that is
only busy, over a limit, out of free slots, behind a runner lock, short of
provider quota or outside its daytime window keeps the old start. A proof
needs a worker for each platform, so its wait also starts `no worker can take
it` when one platform has no worker left: every worker is out for such a
reason or does not have it (`needs android, this worker has none`), however
idle the others are. The hub dashboard counts the
first kind as a problem (`Needs attention`, `1 issue cannot be taken by any
machine: …`); it also counts a `Limited` machine (GitHub intake off) as one.

**`[hub.allowed_workers]` is the policy on top.** A repo with a list is only
ever placed on the workers in it, and waits when none can take it. A worker
label added by hand during an open cycle that names a worker outside the list
is removed again (`worker_not_allowed` in `hub_events`); the cycle goes on
unchanged. Lanes already running on a worker stay there when a list changes.
The hub cannot stop a worker's own poller from starting an issue that someone
labels `atr:<worker>` directly with no hub cycle open; what a worker may run
at all is its own `[[repo]]` list.

`runner_lock` (per worker, `runner_lock = true`): the hub treats a held lock as busy. The lock is read from the worker's own `/status` (`[host] runner_lock_path` on that host), never over SSH. The worker keeps honouring its lock locally whatever the hub does.

## Outcomes

Source of truth: each worker's `/status`. The hub reads it every `status_poll_interval`, and at once when that worker pushes a task report (below). Tasks are listed newest first. The lane's task is the first match, not an older round later in the list.

A claimed lane matches the watch repo's name and issue number and a key ending `-ios`/`-android` (whole-issue lane: no suffix). A dispatcher key also matches: `{worker}-{issue}-{sha}-{ios|android}` with an optional `-rN` round (`mhost-347-3ea14be3-ios-r3`, `m1-347-3ea14be3-android-r2`). The sha is 7 or more hex characters and is not the issue number, even when it is all digits. The issue column may be null. The repo may be the `[[repo]]` name, `owner/name`, or a checkout path whose last component is that name or `{name}-atr`.

| Worker state | Hub reads |
|---|---|
| `done`, `waiting` (parked after success) with a non-failing last outcome | passed |
| the same on a **proof** lane (`ios`, `android`, or a whole-issue lane of kind `proof`), or a **coding** lane whose task targets an existing pull request and so shows a `verdict` field (#528; its `FAIL` never rests green: the worker parks it `needs_attention`, read as failed below), whose `tasks[].verdict` is not `PASS` | `NOT PROVEN`, `FLAKY`, null (no verdict line) or no field (a worker older than #362): `not_proven`; `FAIL`: failed. The lane's reason is the verdict line (`VERDICT: NOT PROVEN — fixtures not reset`). Final: no retry and no move |
| the same on a **coding** lane, when the task reports `undelivered` work in its worktree and has no `pr_url` (and is not check-only) | failed (`passed with nothing delivered: 3 uncommitted files in the worktree (the task's output is reply)`) |
| `failed`, `needs_attention`, `cancelled`, or a parked task whose last outcome is `failed`, `stalled`, `error`, `task_timeout`, `unavailable`, `interrupted`, `reaped`, `cancelled` | failed |
| `queued`, `running`, `held`, an automatic transient retry pending, or no task yet | pending |
| worker unreachable `MISS_LIMIT` (3) polls in a row | failed ("worker unreachable") |

`needs_attention` is a failed end state. It wakes once the lane is final (see the fail path). It does not wait for the other lane.

A coding lane passes only on delivered work (#299). A proof or research lane is over when its task has answered; a coding lane is over when a commit is on the remote or a pull request is open. When `atr:code` (or another coding label) is placed on an **existing pull request** (#512), the worker targets that pull request's head branch (fast-forward only, rebasing on a clean move, never force-pushing, never opening a duplicate PR; fork PRs and protected head branches end `needs_attention`), posts an `atr code (` comment with an explicit `VERDICT:` line on every ending (proven, not proven, push refused, or a pull request that merged or closed before the task started). A new head SHA does not supersede an open cycle whose lanes are all coding lanes: the worker's own push moves it, and so may an outside push, which the worker rebases onto once at push time instead of the cycle restarting (#528). Such a lane passes only on its agent's `VERDICT: PASS` (#528): its commits are pushed on `NOT PROVEN` and `FLAKY` too (only `FAIL` holds them back), but the lane ends `not_proven`. Two rules keep "passed" from meaning less than that:

- The worker checks its own `pr` and `branch` tasks. After a green run it commits, pushes and opens the pull request before the task shows `waiting`, so the hub never reads a pass while the delivery is still to come. When no pushed commit and no pull request exists for the task's branch, or files are still uncommitted, the task ends `needs_attention` and its `why` is `passed with nothing delivered: <what is missing>`. The hub reads that as failed, in the worker's words. The worktree stays on the worker.
- The hub does not pass a coding lane whose work is still in the worktree (the row above). A task with another output keeps resting as `waiting`: `reply` posts nothing for a GitHub issue, so its edits stay in the worktree. When such a task finishes, the worker records what it left there (uncommitted files, commits that are on no remote) and shows it as `tasks[].undelivered`; the hub fails the coding lane with that text. A task with a `pr_url`, a check-only task, and a task whose tree is clean pass.

A proof lane passes only on its own verdict (#362). A green run only means the agent answered: one app repo's iOS lane ended "still NOT PROVEN" and the hub woke `passed`. Every proof/test lane is told to end its final message with `VERDICT: PASS|FAIL|FLAKY|NOT PROVEN`; the worker shows the last such line as `tasks[].verdict` (`PASS`, `FAIL`, `FLAKY`, `NOT PROVEN` or null) and `tasks[].verdict_line`. The worker enforces that verdict against the lane's `FLOW:` lines (#703, #707): a flow with failures and a later pass (rerun or some repeat loops) makes the lane `FLAKY`, one that never passed or passed its first run and failed every repeat loop (0 of N loops) makes it `FAIL`, and the written word is replaced when it claims more (`verdict_line` then reads `VERDICT: <word> - atr override, …`; see [HOW-IT-WORKS.md](HOW-IT-WORKS.md#a-proof-lane-is-pre-authorized)). `PASS` passes the lane. `FAIL` ends it `failed`; `NOT PROVEN`, `FLAKY` and a missing verdict end it `not_proven`. Both are final: the lane ran, and a retry or a move would prove nothing new (to run it again, comment on the issue or `atr retry <key>` on the worker, then re-label). The log says `hub: proof lane did not pass: <reason>`. A worker older than #362 shows no `verdict`, so every proof lane on it ends `not_proven` with `no verdict: the worker reports none (…; upgrade it)`: bring every worker to the hub's version, as the [upgrade order](hub-and-workers.md#upgrade-order) says. A coding lane on an existing pull request (#512, its task shows a `verdict` field) is held to the same rule (#528); other coding lanes and research lanes have no verdict rule.

A worker older than this rule reports no `undelivered`, and still shows a `pr` task as `waiting` when its push or `gh pr create` failed; the hub cannot tell and passes both. Upgrade the workers with the hub: `atr doctor` on the hub warns (`hub version <worker>`) about a worker that reports a version older than v0.1.77, the first release with this rule, and about any worker that runs another release than the hub (#418, below).

**Which version runs where (#418).** The hub's answer to every `POST /hub/report` carries `hub_version` (it always has), and the worker now keeps it (`hub_report.hub_version` in its `/status`). Both sides compare releases (`major.minor.patch`; two builds of one release are the same version) and flag a mismatch: on the worker `atr status` ends the `hub report:` line with `; hub atr <version>` and `(this atr is behind)` / `(this atr is ahead)`, and `atr doctor` adds a `hub version` line (warn on a mismatch); on the hub the `hub heartbeats:` line of `atr status` names each worker's atr release with `(behind the hub)` / `(ahead of the hub)`, `atr doctor` warns `hub version <worker>`, and the dashboard card has the badge `atr behind the hub` or `atr newer than the hub` (`/hub.json` `workers[].version_behind` / `version_ahead`). Nothing on the wire changed: a worker that reports to a hub without the field shows no hub version and no `hub version` line.

## Commit statuses

With `[hub] review_labels` set (#356) the hub writes commit statuses on a pull request's head with its own token, one per lane. They are information only: the hub never makes them required checks and changes no branch protection. With `review_labels` empty (the default) the hub writes none.

| Context | Lane | `pending` | `success` | `failure` | `error` |
|---|---|---|---|---|---|
| `atr/review-cli`, `atr/review-agy` | review | lanes handed out (or moved) | `PASS` | `CHANGES` | lane failed (worker unreachable, no ack, agent failed), or no verdict reported |
| `atr/ios`, `atr/android` | proof | lanes handed out (or moved) | `PASS n/m` | `FAIL n/m`, `flaky n/m`, a hard flow failure | lane failed for another reason, or no verdict reported |

The verdict comes from the worker: when a review lane's or a proof lane's turn ends it records the lane, the commit it ran on and `PASS` / `CHANGES` (review) or `PASS` / `FLAKY` / `FAIL` with the loop count (proof, from the last line of the answer that names one; a count `n/m` decides by the proof rule: `m/m` PASS, `0/m` FAIL, else FLAKY). `/status` shows it as `tasks[].lane_result` (`{lane, sha, verdict, passes, of}`), read from the state db. The status goes on the commit the lane ran on; if that is not the head the hub handed out, that head's context becomes `error` (`ran on <sha>, not this commit`). A state is not written again while it is the last one the hub wrote for that context and commit (`hub_notes` kind `commit_status`), so `pending` after an `error` (a new claim on the same head) is written; a write that fails is logged. A proof on a plain issue (no head commit) gets no status. When a new head SHA supersedes a cycle, each context whose last status on the old head is `pending` becomes `error` `superseded`. Statuses are public, so their descriptions name no worker: `pending` reads `review on a worker` / `proof lane on a worker`, a worker name in a failure detail becomes `<worker>`, and host names, tailnet names and addresses, home folders and internal rule ids are replaced too (#408, `src/public_text.rs`).

`atr doctor` on a hub with `review_labels` set prints `hub commit statuses <owner/repo>` for every repo the hub watches: it posts a status on the commit `0000000…` with the hub's own `gh` and token. GitHub answers 422 (no such commit) to a token that may write statuses and 403 or 404 to one that may not, so nothing is ever written. A refusal fails the check (give the token Commit statuses: Read and write, or `repo:status` on a classic token); no answer warns.

## Worker reports and heartbeats

A worker pushes to the hub so the hub does not have to wait for its next poll.

On the worker:

```toml
[hub_report]
hub_url = "https://mhost.example.ts.net"   # the hub's HTTP listener (base URL)
worker = "m1"                             # this host's [[worker]] name on the hub
heartbeat_interval = "30s"                # default; 5s to 10m
```

The worker looks at its own task table every 2 seconds and sends one `POST <hub_url>/hub/report` (JSON, 5 second timeout, no redirects):

| Sent | When |
|---|---|
| `queue` | a task is waiting (`queued` or `held`) when the worker looks: a new task that has not started yet, or one that was put back |
| `start` | a task goes to `running` |
| `finish` | a task ends `done`, or parks (`waiting`) after a run that did not fail |
| `fail` | a task ends `failed`, `needs_attention` or `cancelled`, or parks after a failed, stalled, timed-out or interrupted run |
| heartbeat | every `heartbeat_interval` when nothing else was sent. Every report carries it: running task keys, queued and held counts, intake paused, task-type slots, atr version, and `watch: true` when the worker runs `[telegram.watch]` itself ([watch on worker tasks](#watch-on-worker-tasks)). |

A task gets one report per look, for the state it is in at that moment. An idle worker starts a new task inside the same 2 second look, so its first report is `start` and no `queue` is sent; on a busy worker the task waits and `queue` comes first. Whichever comes first is the ack for the lane: the hub reads `/status` and records the task.

Only top-level work tasks are reported (no plan, review or compare-arm tasks, no chat sessions). The first report after a start is marked `boot`. If the hub does not answer, the worker keeps up to 100 task reports and retries every 15 seconds or `heartbeat_interval`, whichever is shorter. It logs one warning at the first failed report (`hub report failed: keeping task events from now on (up to 100) and retrying: ...`), then one line when the hub answers again, with the number of kept task reports that went out with that report: `hub report: the hub answers again, sent 3 kept event(s)`. Past 100 the oldest are dropped; that is logged once (`more than 100 task events are waiting for the hub, dropping the oldest`) and the line at the end names how many. While the hub is down, `pending_events` in `atr status --json` (`hub_report`) is the live count. Nothing else on the worker waits for the hub.

On the hub (`POST /hub/report`):

1. The report must name a `[[worker]]` from the hub's config, else `404`. An atr that is not a hub also answers `404`.
2. The heartbeat is stored in the `hub_heartbeats` table (one row per worker, kept across restarts).
3. A report with a task event, or a `boot` report, makes the hub run its outcome pass now: it reads every worker's `/status` and updates lanes, exactly as the timed poll does. Reports that arrive together are folded into one pass, at most one every 2 seconds.

**The report is a doorbell, not a verdict.** A lane passes or fails only from what the worker's own `/status` shows. So the route needs no token: a forged report can make the hub poll early or show a wrong heartbeat age, and nothing else. That holds when `[hub] command_token_file` is set: a report without that key as a bearer token (or with a wrong one) stores the heartbeat and asks for the early poll, and the hub takes nothing else from it (see `POST /hub/report` below). Without a `[hub] command_token_file` the hub cannot tell reports apart, so every report is taken in full, as before. A pass started by a report never counts a "worker unreachable" miss; only the timed poll does, so three misses still mean three polls `status_poll_interval` apart.

**Where the heartbeat shows.** `atr worker list` appends `· heartbeat 12s ago, last report finish app-repo-12-ios 40s ago` to each worker, `· heartbeat LATE 9m ago` after three missed intervals (at least 90 seconds), and `· no heartbeat yet` for a worker that never reported. `atr status` prints one `hub heartbeats: …` line, `/status` and `dashboard.json` carry `hub_heartbeats`, the header of the hub machine's own page (`/machine`) shows `hb 12s` per worker, and `atr doctor` warns on a late one (`hub heartbeat <worker>`). The [hub dashboard](hub-and-workers.md#hub-dashboard) card's "Last heartbeat" is a different reading: the last time that worker's `/status` answered. On the worker, `atr status` prints `hub report: as m1 to <url> — last ok 12s ago` (or `FAILING (…)`), `/status` carries `hub_report`, `atr doctor` has a `hub report` line, and [the worker's own page](#the-workers-own-page) has a `Last heartbeat to the hub` row.

**One process as hub and worker** (`local = true`): it reports to itself in process. No `[hub_report]` and no HTTP are needed, and a local lane's result is read within seconds too.

**The upgrade slot (#418).** A worker with `[upgrade] follow_hub` adds `upgrade_to` (the hub's version it wants to go to now) to its report, only while it is idle and behind the hub. The answer carries `upgrade_slot` (`true`: this worker may upgrade now) and `upgrade_hold` (`[hub] upgrade_hold`). The hub keeps one lease in its state db (`meta` row `hub_upgrade_lease`, so a hub restart in the middle of a worker's upgrade keeps it with that worker): it goes to the first worker that asks while it is free, is renewed by every ask of the holder, and ends when the holder reports the version it asked for, reports without `upgrade_to`, or has not asked for 15 minutes. Both fields are optional on the wire: an older worker never asks and an older hub never answers them, and a following worker that gets no `upgrade_hold` in the answer does not upgrade. The worker starts only when two answers in a row give it the slot and its reports are getting through, so a lease the hub lost (restart, expiry) is never used from memory. Steps and back-off: [hub-and-workers.md](hub-and-workers.md#follow-the-hubs-version).

**Older versions.** A worker without `[hub_report]`, or an older atr, never reports: the hub follows it by polling alone, as before. A worker that reports to an older hub gets `404`, logs the warning once, and carries on.

### Human prompts and CLI login health

Workers can opt into two checks under `[prompt_alert]` in their own `config.toml` (`enabled = false` and `login_check = false` by default; see [CONFIG.md](CONFIG.md#worker-human-prompt-and-cli-login-health-checks-prompt_alert)):

- **macOS human prompts (`prompt_state` on `POST /hub/report`):** active prompt types (`auth_prompt`, `keychain_prompt`, `permission_prompt`, `update_prompt`, `loginwindow`) and each prompt's first-seen UTC timestamp. Omitted when disabled, non-macOS, or before the first check completes. Text only; no screen capture.
- **Daily CLI login health (`login_health` on `POST /hub/report`):** per-CLI status (`ok`, `expiring` with UTC expiry, `expired`, `logged_out`, `unknown`) for enabled `claude`, `grok`, `codex`, `cursor`, `agy`, and `opencode` providers. Omitted when `login_check = false`. Never contains token, refresh-token, or API-key values.

**Only the hub notifies.** The worker never sends chat messages for these checks, even when the hub is unreachable. On the hub, alerts go out through its Telegram and Slack bot (the same chat-alert path used for task alert cards) under two filterable events:

| Event | When the hub sends | Example message |
|---|---|---|
| `human_prompt` | Once when a `(worker, prompt type)` first opens | `atr: worker host-a is waiting on a human: auth_prompt (password / authorization dialog), since 2026-12-15 14:21 UTC` |
| `human_prompt` | Once when that prompt type is no longer reported | `atr: worker host-a cleared: auth_prompt, waited 37m (since 2026-12-15 14:21 UTC)` |
| `login_health` | Once per `(worker, cli, state)` when expiring within `login_warn_before`, expired, or logged out | `atr: worker host-a login: claude expires 2026-12-17 09:00 UTC (in 2d)` / `atr: worker host-a login: codex is logged out` |
| `login_health` | Once when a previously reported login is healthy (`ok`) again | `atr: worker host-a login fixed: claude` |

Rules:

- Both `human_prompt` and `login_health` can be filtered with `[telegram] events` and `[slack] events` (included by default when `events = []` and under `alerts = "failures"`).
- **Deduplication, atomic outbox, and hub restarts:** open prompts (`prompt_alert_open:<worker>`), reported unhealthy logins (`login_health_state:<worker>`), and pending alert rows (`prompt_alert_outbox:*`) are written together in one SQLite transaction. Outbox rows are removed only after synchronous delivery to eligible chat channels succeeds (retried with per-channel completion tracking for up to 24h on transient failures), so repeated reports and hub restarts neither duplicate nor lose alerts.
- **State transitions:** a login moving from `expiring` to `expired` sends one new alert; `unknown` never alerts and never clears a previously reported problem; disabling a previously unhealthy CLI clears its hub state and sends one resolved message (`login fixed: <cli> (no longer enabled)`); all-healthy login reports are silent.
- **Stale worker:** if a worker with an open prompt stops reporting, the hub leaves the prompt open and does not send "cleared" (the hub's existing stale-heartbeat handling applies).

### What a worker-only host still polls

Pushing covers the worker-to-hub direction only. The hub still has no write path to a worker.

| A worker-only host | Still polls? |
|---|---|
| GitHub, for its own labels (`atr:<name>`, `:ios`, `:android`) on its `[[repo]]` list, every `[github] poll_interval` | **Yes.** The hand-over is the label. This is how a task starts on the worker, and how follow-up comments reach it. It needs its own GitHub token. |
| GitHub, for intake labels (`atr:go`, class labels) | No. Only the hub reads intake. |
| The hub | No. It only sends reports. |
| Its own task table (local SQLite, every 2 seconds) | Yes, to find what to report. No network. |

And the hub still polls each worker's `/status` every `status_poll_interval` (default `2m`). That poll is the safety net for a lost report, a worker that does not report, and "worker unreachable".

## The worker's own page

Every worker (`atr serve --role worker`, the worker service that `atr service install` sets up) serves one small read-only page at `/` of its own port: `http://127.0.0.1:7420/` with the default `listen`. It is on by default and needs no setting. A single host with a hub and a worker has it on the worker's port, and so does every worker host of a larger swarm, the worker on the hub host included.

What it shows, in plain words:

| On the page | Where it comes from |
|---|---|
| The machine's name | `[hub_report] worker`, the name the hub knows it by. Without it, the computer's name. When the two differ the computer's name has a row of its own. |
| `Up` (`idle` or `working`), `Draining`, `Paused`, `Busy` or `Needs attention` | `Draining`: the hub drains this worker (`atr worker drain`, `[[worker]] drain`); the hub says so in its answer to the worker's report. `Paused`: `atr pause` on this machine. `Busy`: the host gate (load or memory) holds new work. `Needs attention`: GitHub sign-in is failing here. |
| atr version, running since | This process. |
| Load, memory | The `host.compute` numbers that `/status` carries. |
| Slots | `host.slots`: in use and maximum, in total (coding plus testing) and per type, for example `1 of 4 in use (coding 1 of 2, testing 0 of 1); research 0 of 3`. |
| Its hub, last heartbeat to the hub | `[hub_report]`: the hub's address and the last report the hub answered. `late: …` after three missed intervals (at least 90 seconds), `the hub is not answering; it last answered …` when the last report failed (the error is in a row of its own, `Why the last report failed`), `this machine does not report to a hub` without `[hub_report]`. |
| Running now | Each running task: its title (a link to the pull request or the issue), `repo #N`, the lane, and for how long. Five at most, then `and N more`. |
| `N tasks are waiting to start; N tasks are on hold.` | Counts, never a list. |

Times read `11:05 UTC (15:05 Dubai)`: UTC first, then the city of `display_timezone` in brackets (no brackets when it is `UTC`). The page has no task names, no raw states and no JSON. It does not show the queue, finished or failed tasks, provider usage or logs: those are on the hub dashboard. It is server-rendered HTML with no JSON route: without JavaScript it still renders in full with a manual Refresh link. With JavaScript a small inline script fetches `/?fragment=1` every 10 seconds to update the page in place instead of reloading the whole document, pausing while the tab is hidden (`visibilitychange`) and refreshing once when it becomes visible again.

**Only on the machine itself.** The page answers only a request for which all three hold: the connection comes from this machine (a loopback peer address), `Host` is `127.0.0.1`, `localhost` or `::1`, and it carries no proxy header (`X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `Forwarded`, `Tailscale-User-Login`). Tailscale Serve connects to loopback and adds those headers, so `https://<host>.<tailnet>.ts.net/` answers 404 for `/` even when Serve maps the worker's whole port; `/status` still answers there. With `listen = "0.0.0.0:<port>"` the page still answers `127.0.0.1` only. A worker whose `listen` is one other address has no loopback side, so nothing can read its page. A worker never opens the extra `[dashboard] bind` listener. The [hub dashboard](hub-and-workers.md#hub-dashboard) stays the only page on the tailnet.

**The full page.** A worker answers 404 at `/machine` and `/dashboard.json`. `[dashboard] worker_page = true` keeps this machine's full page at `http://127.0.0.1:<port>/machine` (with its `/dashboard.json`) under the same rule, and the small page then links to it. `atr service install` does not set it. `[dashboard] enabled = false` turns the small page off as well. A worker that runs the bots of an [assistant roster](CONFIG.md#roster-page) answers `/roster` under the same rule as its `/dashboard.json`; the hub shows only the bots in its own config ([who serves what](hub-and-workers.md#who-serves-what)).

**`Draining` needs a hub of this version or newer.** The hub's answer to `POST /hub/report` carries `drain`, and the worker keeps the last answer (`hub_report.drain` in its `/status`). After `atr worker drain` the word changes at the worker's next heartbeat (`heartbeat_interval`, default `30s`). A worker that reports to an older hub, or to none, never says `Draining`.

## Observed lanes

The hub also records proof lanes it did not claim, when `/status` shows them. It decides per issue, from the newest task of each lane:

| What `/status` shows for the issue | Adopted? |
|---|---|
| a lane whose task is `needs_attention`, `running`, `queued` or `held` | yes |
| nothing live, and a lane that ended in a failure at most 24 hours ago (`finished_at`, RFC 3339, on `/status` tasks; `updated` from a worker older than #246, which has no `finished_at`) | yes |
| nothing live, only successes that finished in the last 24 hours, for **both** the iOS and the Android lane | yes |
| nothing live, and a success for one lane only (the other lane has no task, or only one that finished more than 24 hours ago) | no. There is nothing to wake for until the other lane is there |
| only tasks that finished more than 24 hours ago | no. `/status` keeps them forever, and waking each one would replay history |

When an issue is adopted, every lane it has a task for is recorded in the same pass, so a parked success sits next to a `needs_attention` sibling.

A task whose issue or pull request is merged or closed on GitHub is not adopted (see [Merged and closed issues](#merged-and-closed-issues)).

Adopting does not edit GitHub, does not retry, and does not move the lane. The dispatcher already used `-rN`. A round of 2 or more is stored as already retried. A pass wake still waits until both iOS and Android have passed, so one observed success stays silent while the other lane is unseen or still running. A final fail does not wait. One wake is recorded, as for a claimed issue. A claim edit that fails afterwards restores the rows and the wake it replaced, so a later intake attempt cannot forget a wake already sent.

### First start on a new state db

A hub whose `state_db` has never held a cycle does not know which of those tasks are old. So the first time it reads a worker's `/status`, it records every task that worker shows (table `hub_baseline`) and treats them as history: no lane, no cycle, no retry, no end-wake, whatever their state (`done`, `failed`, `needs_attention`, idle, or still running). This happens once per worker, on its first good read, so a worker that was down when the hub first started is recorded when it first answers. A worker added to the hub later is recorded the same way.

A recorded task stops being history as soon as its status changes; the log says `hub: a recorded task changed status; it is followed from now on`. From then on it is looked at like any other task the hub finds on a worker, by the table above. So that line does not always mean a cycle opens:

- a lane that was running at the first read and then **fails** is adopted, and woken for;
- a lane that was running at the first read and then **parks after a success** is adopted only when the other lane of that issue is there too. Alone it is not adopted: no cycle, no wake;
- a parked task that is answered and runs again is adopted while it runs.

A task that appears after the first read (a new key, such as a later `-rN` round) is adopted by the same table. Issues the hub claims itself are never affected.

The hub log says what it did: `hub: new state db; …`, then one `hub: first read of this worker; …` line per worker with the number of tasks recorded.

To adopt what the workers show now instead, start the hub once with `atr serve --role hub --import-history`. That is what a hub did up to 0.1.75: every task that is live or was updated in the last 24 hours opens a cycle and can send an end-wake. The flag also drops tasks already recorded as history. Use it for one start only, and do not put it in the service definition.

A `state_db` that already holds hub cycles (a hub upgraded from 0.1.75 or older) is not treated as new: nothing is recorded for the workers in its config, and it keeps adopting as before.

## Merged and closed issues

The hub works only on issues and pull requests that are open on GitHub. For one that is merged or closed it does not claim, adopt, retry, move, reassign, expire or end-wake, and it tells the notify agent nothing.

- **Claim.** Intake lists open issues and pull requests only. An intake label or a worker label (`atr:<worker>`, `atr:<worker>:ios`, `atr:<worker>:android`) left on a merged or closed one starts nothing.
- **Adopt.** Before a task found on a worker's `/status` starts a record (see [Observed lanes](#observed-lanes)), the hub asks GitHub for the state of its issue with one `gh issue view <n> --json number,state` (that call also answers for a pull request number, with `MERGED`). Merged or closed: no record and so no wake, whatever state the task is in and however long it stays on the worker. The answer is kept for 10 minutes (`hub_notes`, kind `gh_closed`) and then asked again, so a task of a reopened issue is followed again.
- **Open cycle.** On every `status_poll_interval` poll the hub asks GitHub once per open cycle. It also asks right before a retry, a move, an ack-timeout reassign or release, an expiry and the end-wake, so a pass started by a worker's report cannot act on a closed issue either. An issue costs at most one `gh` call per pass. When the answer is merged or closed the cycle is dropped: its lane rows and a wake still owed are deleted, one `issue_closed` event with `merged` or `closed` is written to `hub_events`, nobody is woken and GitHub is not edited (labels on the closed issue stay as they are). `atr hub cycles` no longer lists it, and its workers count as free again.
- **Finished cycle.** A cycle that ended and sent its wake before the issue closed is history. It stays in `atr hub cycles --all` and costs no GitHub call.
- **GitHub does not answer** (`gh` fails or times out). That is never read as closed. Nothing new is adopted until GitHub answers; a cycle the hub already holds goes on as before, including its retry, move and end-wake.
- **The task on the worker.** The hub does not cancel or remove it. It stays on that host (`atr cancel <key>` there) and the hub ignores it.
- **A task that ended `needs_attention`.** On every `status_poll_interval` poll the hub asks GitHub about the pull request of each worker task that ended `needs_attention` in the last 24 hours (its `pr_url`, else its issue from `issue_url`), only for a repo the hub has a `[[repo]]` for and at most once per 10 minutes per item (`hub_notes`, kind `attention_gh`, with `open`, `merged` or `closed`; kept 30 days, as long as the Failed tab reaches back). A merged or closed one waits on nobody: the dashboard keeps its row in the **Failed** tab (`needed a look, pull request merged since: …` or `sent back to <owner>, pull request merged since: …`) but does not count it as stuck, as needing a look or as sent back. A pushed report never asks GitHub. A reopened one counts again after the next answer.

A reopened issue is claimed again when someone puts an intake label on it.

## Fail path

When `retry_once = true` (default) and the lane has not been retried or moved:

- **Local worker**: `atr retry` in process (same code as `atr retry <key>`).
- **Remote worker**: move the lane. The hub swaps that worker's lane label for a free, healthy other worker's lane label in one `gh issue edit`. The hub never calls a worker's `/mcp` and never copies a token.
- **Unclaimed timeout (`ack_timeout`)**: if a hub-claimed lane never shows a task on its worker within `[hub] ack_timeout` (default `3m`, `0` = off; a reporting worker's first report for the task, `queue` or `start`, makes the hub see it within seconds), it is reassigned once to another healthy worker (with a `ack_timeout_reassigned` event in `hub_events` and a notify to the repo's `notify_agent`), or released (worker label removed, lane failed, `ack_timeout_released` event, urgent end-wake + kept class label removed) if no other worker can take it or it was already moved.
  - **A worker that already has the task is never left (#363).** A run counts for a cycle only when it started after the lane was handed over: the hub compares the lane's claim time with the task's `run_started_at` (the start of its latest run, on `/status` since #363), and falls back to `finished_at` / `updated` for a task that never ran and for an older worker. `updated` alone is not enough: a label poll rewrites it while an old run goes on, so that run read as the new cycle's ack and its pass passed the lane. A re-label does not run a task again (only a new comment or `atr retry` does), so before it moves or releases a timed-out lane the hub looks for the lane's task on that worker with no time limit. Still live (queued, running, held, a retry pending): the lane waits on that worker (its detail starts `waiting:`, the dashboard says the machine is still busy with a run from before, log `hub: unacked lane not reassigned: the worker still has the task from before the assignment` once); a run that starts after the assignment is the ack and ends the lane as usual. Resting, whatever its result (passed, failed, `needs_attention`, `cancelled`): the lane ends `failed` on that worker with `not run in this cycle: <worker> ran <key> before this assignment and has not run it since (<earlier result>); comment on the issue or `atr retry <key>` on <worker> to run it again`, no retry and no move (`ack_prior_outcome` event, log `hub: unacked lane not reassigned: ended failed, not run in this cycle`). An earlier pass never passes the lane: a new head commit supersedes a cycle and the worker does not run its finished task again for it. Only a lane whose worker shows no task for it at all is reassigned or released; its log line `hub: reassigned unacked lane` carries `reason="no ack: <worker> showed no start, finish or fail for this lane within <limit>s (waited <n>s)"`.
- **Open cycle max age (`cycle_max_age`)**: any open cycle older than `[hub] cycle_max_age` (default `6h`, `0` = off) closes as `expired`, removes stale worker/class labels, records `cycle_expired` in `hub_events`, and sends an urgent end-wake. Use `atr hub cycles [--all] [--json]` to list cycles and `atr hub reset <repo>#<n>` to close one manually.
- No healthy worker to move to, or already retried/moved once: **final fail**.

All lanes are recorded before any failure is handled, so one lane passing in the same poll frees its worker for the move.

## End wake

Exactly one Tincan ping per issue, to `[hub] notify_agent` (no default: when it and the repo's `notify_agent` are empty, no wake is sent; the wake is recorded as pending, then given up after the retry attempts, never as sent) or, when the issue's `[[repo]]` sets `notify_agent`, to that agent, through the existing `[notify.tincan]` binary/timeout/scrubbing. A review cycle goes to the pull request author's agent instead (`[hub.author_agents]`, see [Review lanes](#review-lanes)):

- when every lane has passed (a proof issue only once both the iOS and Android rows exist and both have passed), or
- when every lane has ended and at least one proof lane is `not_proven` (#362): verdict `not_proven`, urgent like a failure. It waits for the other lane, as a pass does; a final failure or an expiry does not wait. Or
- as soon as one lane has finally failed (after retry/move, or immediately for an observed lane, including `needs_attention`). Later results for the other lane do not ping again.

Never on start, never mid-retry, and never for an issue or pull request that GitHub has merged or closed: that cycle is dropped without a wake (see [Merged and closed issues](#merged-and-closed-issues)). The text holds the issue URL, the verdict and one line per lane (worker, state, task key, result line). When the cycle did not pass, the first line also names the lanes that did not (`atr-hub: acme/app#432 not_proven (ios not_proven)`), and a proof lane's result line is its verdict line. It is recorded in `hub_wakes`; a restart never repeats it. A failed send is retried on later polls, at most 3 attempts, then recorded as `gave_up`. `[notify.tincan] enabled = true` is required (doctor warns otherwise).

When the cycle ends (every lane passed, or a lane has finally failed) the hub removes the class label in one `gh issue edit` if that label is also an intake label, so a leftover `atr:test` or `atr:code` cannot start another claim. A class label that is not an intake label is left in place. A new claim of the same issue (the app team re-applies an intake label after that removal) starts a new cycle and may wake again. The removal is recorded in `hub_notes` so a restart does not edit twice; the same table dedupes the multi-class comment. A 0.1.66 database ignores that table.

## Needs attention: sent back to the repo owner

A task that ends `needs_attention` (nothing delivered, an unpushed commit, a check-only run that changed files, no changes made, …) usually needs the agent that owns the repo, not a person. Set the owner per repo (#424):

```toml
[[repo]]
name = "app"
github = "example/app-repo"
owner = "app-bot"            # one Tincan agent name; empty = off

[notify]
human_classes = []           # classes that stay with a person; empty by default
```

- **Who hears about it.** The owner gets one `[notify.tincan]` message per `needs_attention` event (and per wall-clock cap that parks a task, class `cap_exhausted`), with `owner=` and `class=` next to the task, repo, issue/PR and branch/SHA. A class listed in `human_classes` keeps the usual route (task owner, `[labels.*] notify_agent`, `default_agent`) and the usual "needs you" wording. Classes: `tests_modified`, `source_modified`, `cap_exhausted`, `verify_failed`, `review`, `no_op`, `check_only_modified`, `nothing_delivered`, `other`. The repo is found from the task's checkout path, slug or name, else its key prefix. The class is read from the reason line atr writes, never from model text quoted after it; a name that is not a class matches nothing.
- **The hub sends it, not the worker.** A worker that reports to a hub over HTTP (`[hub_report] hub_url`) posts nothing to Telegram, Slack or Tincan for a `needs_attention` its repo owner has. Its next report to the hub carries the owner and a one-line note (class, repo, issue, pull request, branch and head of the worktree, then what happened). The worker holds it in its state db, so it rides on every report (after a restart too) until the hub answers that it stored it. The hub stores it before it answers, and the hub loop sends it to the owner once over its own `[notify.tincan]` (so the hub needs `enabled = true` there); a failed send is tried again for a day. One the hub will not send (it names no owner for that repo, or its `[notify.tincan]` is off), one the worker could not hold, or one the hub has not taken after 30 minutes, the worker sends the usual way after all. The hub decides who: its own `[[repo]] owner` of that repo (found by the worker's checkout path, else the `<name>-` prefix of the task key). The worker's owner is used only when the hub's config names that agent as the owner of some repo, so a report (which carries no token) cannot aim the hub's Tincan at any other agent. Shadow tasks stay silent and are never shown as sent back; they count as stuck on the dashboard while their pull request (or issue) is open and they ended in the last 24 hours; older ones stay in the **Failed** tab without the stuck count. Only a `needs_attention` whose notify went out (or was held for the hub) is shown as sent back; a park that told nobody (a self-heal park) stays stuck as before, with the same two conditions (open, and ended in the last 24 hours). A single process that is hub and its own `local = true` worker sends it itself, as does a worker without a hub. Set `owner` and `human_classes` the same on the hub and its workers.
- **What the dashboard says.** The row reads `sent back to <owner>: <why>`. It is not counted as stuck, adds no "needed a look" line and does not make the headline "Needs attention"; the summary ends with `sent back to <owner> (N)` (`overall.sent_back` in `/hub.json`). The hub reads the worker's `attention_class` and `sent_back_to` from its `/status`, and its own `human_classes` decide. A `needs_attention` task is a problem only while it is not handled: no owner has it and its pull request (or issue) is still open. One whose pull request GitHub has merged or closed since is neither stuck nor counted as sent back (see [Merged and closed issues](#merged-and-closed-issues)); a cancelled task is not counted either. Only an unhandled one adds `N tasks needed a look in the last 24 hours`.
- **What the other views say.** The Telegram card reads `↩️ <key> sent back to <owner>: <what happened> (try N/M)` with no ✋. `atr status` and the Telegram `/status` card mark the row `sent back to <owner>` and end the failing header with `sent back to <owner> (N)`; the **Other hosts** section says the same for other machines. The MCP `list_tasks` and `task_status` carry `sent_back_to`. The daily digest lists these under "Sent back", not "Needs you".
- **How the owner resolves it.** With the existing commands on the machine that ran it: `atr retry <key>` (run again), `atr cancel <key>` (stop it) or `atr tasks rm <key>` (discard it and its history). Each takes the task out of `needs_attention`, so it leaves the sent-back count. A new label on the issue starts a new cycle as usual.
- **Without the keys** nothing changes: no owner means the usual route and the usual wording.

## Config

```toml
[hub]
enabled = true
intake_labels = ["atr:go", "atr:test", "atr:code"]
coding_labels = ["atr:code"]      # one worker, whole issue; other intake labels are proof
proof_labels = ["atr:go", "atr:test"]
proof_class_label = "atr:test"   # added on a proof claim; kept when it is the intake label
coding_class_label = "atr:code"  # added on a coding claim; kept when it is the intake label
# repos = ["app-repo"]           # [[repo]] names; empty = every enabled [[repo]] with a GitHub slug
poll_interval = "60s"             # GitHub intake
status_poll_interval = "2m"       # worker /status
retry_once = true
notify_agent = "app-team"
# audit_comment = false

[[worker]]
name = "mhost"
label = "atr:mhost"                # default atr:<name>
local = true                      # at most one: this process. A hub-only service (`atr serve --role hub`) has none
capabilities = ["ios", "android"] # default both (omitted or [] too)
# preferred_capabilities = ["ios"] # soft: ios first while free; others still fall back
# proof = false                   # coding-only: never an ios/android proof lane

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
runner_lock = true
# daytime_only = true
# window = "08:00-20:00"          # display timezone; this is the default
```

And on the worker `m1` (optional; without it the hub only polls):

```toml
[hub_report]
hub_url = "https://mhost.example.ts.net"
worker = "m1"
```

On the hub the `[[repo]] label` must list only that host's own worker labels (`atr:mhost,atr:mhost:ios,atr:mhost:android`), never an intake label. Intake of a hub-routed repo is the hub's alone: when the config has `[hub] enabled = true` and the repo is one the hub watches, that host's GitHub poller leaves the intake labels alone even if the `[[repo]] label` lists them, so a task cannot start on the hub host behind the hub's back (or a second time, off a kept class label). `atr doctor` warns about the leftover label. A repo outside `[hub] repos` is polled as written. A separate worker service on the same host (what `atr service install` sets up) has its own config with the hub off, so that guard is not on it: the install removes the intake labels from its `[[repo]] label` when it writes `hub.toml` ([runbook](runbooks/HUB-MIGRATION.md)); in a config written by hand, remove them by hand.

## Adding a worker

1. On the new host: install atr, give it its own GitHub token (it stays there), set its `[[repo]] label` to `atr:<name>,atr:<name>:ios,atr:<name>:android`, and serve `/status` on the tailnet (Tailscale Serve, see [REMOTE-ACCESS.md](REMOTE-ACCESS.md)). Keep `listen` on loopback. Serve's MagicDNS `Host` is allowed; a 403 `host header denied` means the name is not this machine's and is not in `allowed_hosts`. It needs an atr that reports `capabilities` in `/status`.
2. Make sure the GitHub repo has the three labels.
3. On the hub: `atr worker add --name <name> --status-url https://<host>.<tailnet>.ts.net/status` (add `--daytime-only --window 09:00-18:00`, `--runner-lock`, `--capabilities ios,android` as needed).
4. On the new host: set `[hub_report] hub_url` to the hub's URL and `worker = "<name>"`, then restart or SIGHUP its service. `atr worker list` on the hub shows `heartbeat … ago` within `heartbeat_interval`.

`add` fetches `/status` first. It requires the URL to answer, `github_auth.level` to be `ok`, and the requested capabilities (default: whatever the worker reports) to be reported live. It then writes the entry (comments kept, `config.toml.bak` backup, SIGHUP). If a check fails it exits non-zero and writes nothing; `--disabled` writes the entry with `enabled = false` so it can be fixed later. A disabled worker gets no tasks. `atr worker list` re-checks every worker live. `atr worker remove --name <name>` deletes the entry only; the host, its token and its tasks are untouched.

## `/status` additions

Read-only, no secrets (also shown to anyone who can already read `/status`):

- `runner_lock`: `{configured, held, stale, since, owner, foreign}` from `[host] runner_lock_path` (a mkdir lock dir with `owner`, `pid`, `started`, and optional `task_pid`, `metro_pids`, `metro_port` files). `held` = the dir exists, its pid is alive, and its owner task is still `running` or `queued` (or the owner is not a task yet and `started` is under two hours). A dead pid, an owner task that is terminal, or a non-task owner older than two hours is `stale` (free). The worker writes `owner` as the task key when a listed pid is that run. `foreign` is true while a live pid is held by an owner that is not a live task; the hub sends one Telegram message per such state (and pings `[notify.tincan] default_agent` when set). Reading `/status` (and the self-heal / gc ticks) stops leftover pids from a stale lock and removes the directory. A lock dir with no readable pid and a live owner counts as held. An empty path stays unconfigured.
- `host.compute`, `host.heavy`, `host.limits`: live compute for placement (above).
- `groups.failing[].why`: for a `failed`, `needs_attention` or `cancelled` task, the first line of its result (else its last run's outcome). Not new, but the hub now reads it: `tasks[]` rows carry no reason, so a failed lane and its end-wake said only `needs_attention` (#299). - `tasks[].undelivered`: on a `waiting` or `done` task that is not a `pr` or `branch` task, what its last turn left in its worktree (`3 uncommitted files`, `1 unpushed commit`, or both). Recorded once when the turn ends, so reading `/status` runs no git; absent when the tree is clean or the task has none. With `tasks[].pr_url` and `tasks[].check_only` it is what the coding-lane rule in [Outcomes](#outcomes) reads (#299).
- `tasks[].verdict`, `tasks[].verdict_line` (#362): on a `waiting` or `done` proof/test lane only, the word of the last `VERDICT:` line of its result (`PASS`, `FAIL`, `FLAKY`, `NOT PROVEN`) and that line without markdown (at most 200 characters), made stricter by the lane's `FLOW:` attempts (#703, #707; the line is then atr's own `VERDICT: <word> - atr override, …`); both null when it wrote none. A task's `finish` report carries the same word as `verdict` (`none` for no line), and the hub's `hub: worker report` log line shows it; the lane's outcome still comes from `/status`. The row's `last_outcome` agrees with it (#685): `success` or `checked` only on `PASS`, else `proof_flaky`, `proof_failed` or `not_proven` (also for no line); the hub still decides the lane by `verdict`.
- `tasks[].run_started_at` (#363): RFC 3339, when the task's latest run started; null for a task that never ran. Unlike `updated` it does not move on a label poll. The hub's lane cutoff reads it first (see the ack-timeout rule in the fail path).
- `tasks[].run_ended_at` (#537): RFC 3339, when that latest run ended; null while it is open or when the task never ran. The hub's watch does not time a task claimed again from a run that is over.
- `tasks[].proof` (#537): `true` for a proof/test lane, by its label (`proof`, `atr:test`, `[hub] proof_labels`, `proof_class_label`) or its key. The hub's watch never retries one automatically.
- `tasks[].lane_result` (#356): on a review lane or proof lane task whose turn ended, `{lane, sha, verdict, passes, of}`: the lane, the commit it ran on, `PASS` / `CHANGES` or `PASS` / `FLAKY` / `FAIL`, and the proof loop count when the answer gave one. The hub's [commit statuses](#commit-statuses) come from it. No prompt text.
- `tasks[].finished_at`: RFC 3339, when the task reached the status it rests in (`waiting`, `done`, `failed`, `cancelled`, `needs_attention`); `null` while it is queued, running or held. The hub reads this, not `updated`, as the finish time: for the 24 hour adoption window above, to tell this cycle's run from an earlier one (a task that finished before the hub handed the lane over is not this cycle's result), and for the times on the hub dashboard. `tasks[].updated` is the last write to the task's row for any reason (a changed label, a comment cursor, a cleared owner, a released worktree slot). A worker older than #246 sends no `finished_at`; the hub then falls back to its `updated`.
- `hub_placement` (hub only): per-worker placement state and issues held by placement.
- `hub_heartbeats` (hub only): one object per `[[worker]]` that has reported: `worker`, `at`, `age_secs`, `stale`, `interval_secs`, `version`, `running`, `queued`, `last_event`, `last_event_at`, `last_event_age_secs`, `reports`, and `detail` (the heartbeat body). `null` when the hub is off.
- `follow_hub` (a worker, #418): `null` while `[upgrade] follow_hub` is off and nothing was recorded; else `enabled`, `state` (what the last check decided, in words), `asking`, `running`, `backoff_until`, `held_version`, `held_reason` and `last` (`{kind: done|failed|held|deferred, from, version, at, line}`).
- `hub_report` (a host that reports): `target`, `worker`, `interval_secs`, `last_ok`, `last_ok_age_secs`, `last_error`, `failures`, `pending_events`, `drain` (what the hub last answered about draining this worker: `true`, `false`, or `null` when it never said), `hub_version` (the atr version the hub last answered with; empty until it answers, or when the hub is too old to send one) and `version_skew` (`behind` or `ahead` when this atr runs another release than the hub, `null` when they match or one is not known; the git sha is not compared), `upgrade_slot` (the version the hub's last answer gave this worker the upgrade slot for, empty for none) and `upgrade_hold` (the hub's `upgrade_hold`, `null` when it never said) (#418). `null` otherwise.
- The hub's page at `/` is the [hub dashboard](hub-and-workers.md#hub-dashboard) for every worker (`GET /hub.json` is its data, hubs only). It is built from these same `/status` reads; a worker needs to expose nothing else. In `--role worker` it serves no full page, only [its own small page](#the-workers-own-page) on the machine itself.
- `capabilities`: `{ios, android}`. `ios` = `xcrun simctl help` works (macOS only), `android` = `adb` on `PATH`, or under `platform-tools` of the SDK that `ANDROID_HOME` / `ANDROID_SDK_ROOT` names, or, with neither set, of the SDK at its default place (`~/Library/Android/sdk` on macOS, `~/Android/Sdk` on Linux). Cached for ten minutes. A service has no shell profile, so `atr doctor` on the worker has an `android` line with the `adb` it found or where it looked ([CONFIG.md](CONFIG.md#android-sdk-android_home)).
- `shared_config`: `null` unless `[shared_config]` is on. On a worker `{mode: "worker", hub_url, worker, version, revision, pulled, error, problems}` (the version of the hub's lists it applied); on the hub `{mode: "hub", version, revision, updated, classes, repos, workers, flagged}` with each worker's `state` (`local`, `in sync`, `drift`, `not following`, `unreachable`, `not checked`). See [hub-and-workers.md](hub-and-workers.md#shared-config).

## Per-PR watch

Opt-in, off by default (`[hub] pr_watch = false`, overridable per repo with `[[repo]] pr_watch = true|false`). With it off on every watched repo, nothing runs and no extra GitHub API calls are made.

Plain-code supervision on the hub (no LLM, no tokens, no chat turn):

1. **Per-PR check.** Every `[hub] pr_watch_interval` (default `5m`), for each opted-in hub repo the hub pages through open pull requests (`repos/<owner>/<repo>/pulls?state=open&per_page=100&page=N`, stopping on a short page; draft PRs are checked like other open PRs) and inspects each open PR in one GraphQL call (`headRepository`, `mergeable`, `mergeStateStatus`, `statusCheckRollup`, `reviewThreads`, and latest activity timestamps). Calls go through the hub's `gh` wrapper and honour the per-owner token mapping. On a GitHub rate-limit error (HTTP 403/429 or GraphQL `RATE_LIMITED`), the hub backs off exponentially for that token/owner bucket only (`pr_watch:backoff:<bucket>` in `meta`, 5m up to 60m), makes zero PR-watch GitHub calls for repos in that bucket until it expires (repos on other tokens/owners keep running), and resumes without duplicating tasks. Stored PR/issue watch records are pruned only when GitHub confirms the item is closed or merged (or an open issue is no longer active).
2. **Same-branch fix.** If the PR is `CONFLICTING` (or `mergeStateStatus = DIRTY`) or a required check on the current head is red (`isRequired: true` with `FAILURE`, `TIMED_OUT`, `ACTION_REQUIRED`, `STARTUP_FAILURE`, or `StatusContext` `FAILURE`/`ERROR`; optional checks and repos without required checks configured are not auto-fixed for CI failures), the hub first verifies the PR head lives in the same repository (`headRepository.nameWithOwner == repo`) — confirmed fork PRs are never auto-fixed and send one owner notice, while an empty/missing `headRepository` is skipped as unknown without permanently marking the PR sent back. For same-repo PRs, the hub picks an available coding worker that has the repo and queues ONE same-branch coding task (`output = "branch"`, `atr add --branch` path) via `POST /worker/task` (authenticated with `[hub] command_token_file` / `[hub_report] command_token_file`, or in process for `local = true`), pinning `expected_head` to the observed PR head SHA so the worker refuses create, fetch, and push unless `origin/<branch>` still points to that commit. The prompt sanitizes check and branch names and instructs the agent to merge the base branch into the PR branch, resolve conflicts, fix red checks, and leave pushing to atr — never rebase and never run `git push` or force-push (delivery verifies the branch and `expected_head` ancestry before running plain `git push -u origin HEAD`, so a moved or non-fast-forward remote tip fails closed).
3. **Dedupe and cap.** Key = `(repo, PR, head SHA, failure kind)`. The same key is never queued twice. Automatic tries per PR are capped at `[hub] pr_watch_max_tries` (default `2`); a push by anyone else does not reset the counter. A try that finishes with the PR head where it was made no progress: since that head is never tried again, the hub tells the repo owner once for that head (same route as the send-back, with `reason=`) rather than wait in silence; the watch goes on, and a new head (anyone's push) still gets the tries left under the cap (#535). After the final try fails (or a new head after the cap is still failing), the hub sends the PR back to the repo's `[[repo]] owner` (or `hub_notify_agent` fallback) through the `#424` durable `[notify.tincan]` outbox and stops.
4. **One open cycle per PR.** A PR with an open hub cycle (proof, review, coding or research) or an in-flight PR-watch fix task is skipped so two writers never push to the same branch. Hub intake also skips claiming a new cycle while a PR-watch fix task is active on that PR. The fix lock clears when the worker's `/status` lists the task as resting or no longer lists it, or after 3 ticks in a row where the worker's status cannot be read (unreachable, or an empty task list); that try then counts toward the cap.
5. **Unresolved review threads.** Active (non-outdated) unresolved review threads are reported in the PR watch state, `atr hub cycles` and the hub dashboard, never auto-fixed.
6. **Quiet ping.** When `[hub] pr_watch_quiet_after` is non-zero (default `120m`; `0` = off), any open, labelled PR — or open, labelled issue that still has an active hub label or open cycle and is not yet `passed` — with no commit, lane result, review, comment or label change for that duration sends ONE ping to the repo owner naming the repo, number, quiet duration and last known state. Deduped per quiet period; no "moving again" ping is sent when activity resumes.
7. **Visibility.** `atr hub cycles` (and `--json`) and the hub dashboard (**Pull request watch**, read-only, plain words, hidden when off and empty) show each watched PR's last check result, tries used and next action. PR watch rows are observation state (not open hub cycles, so they do not block `atr service install`), and both `atr hub reset <repo>#<n>` and Telegram `/hub reset` also clear any stored PR watch record for that number (tries, dedupe keys, send-back). A fix task still in flight keeps its lock (#535), and the next tick releases it the usual way, so a reset never lets a second fix onto the branch while the first runs.

## Watch on worker tasks

`[telegram.watch]` (#402, [CONFIG.md](CONFIG.md)) supervises the tasks of the process that runs it. On a hub-only service those are the workers' tasks, so with `[telegram.watch] enabled = true` in `hub.toml` and the hub's chat bot on (#513), the hub watches them from what the workers already send. Off by default; with it off nothing here runs and the reports are handled as before. Workers need no watch config and keep posting nothing to chat themselves.

| Incident | From |
|---|---|
| failed, needs attention | a `fail` report of a `failed` / `needs_attention` task, and the worker's alert card for that event. The report of a `failed` task carries its last run's `outcome` and the end of its `error` (at most 200 bytes), which give the likely cause (code, infrastructure flake, quota). The card does not go out as well: the incident takes its place. |
| limit | the worker's `fallback` alert card whose `Why:` line is a usage limit (`limit`, `limit; models exhausted`) |
| stuck | a task `running` or `queued` past `stuck_after`: a running task from its latest run's start in the worker's `/status` (`run_started_at`) or its `start` report, whichever is newer (a task claimed again is `running` before its new run opens; a run `/status` shows ended, `run_ended_at`, never counts), else from the time of its `queue` report, else from the row's last change; a task that finished, or that `/status` shows moved on, raises nothing. Only a report with the hub's key moves these report times: a forged `start`, `queue`, `finish` or `fail` cannot raise a false stuck card or hold a real one back, and without the key `/status` alone is the clock |
| ready to merge | a worker task's `pr_url` in `/status` whose pull request is open with every check and commit status green, including `<review_status_prefix>/review-cli` (every `pr_check_interval`, one line per head) |

Each incident is keyed `<worker>/<task>` and told once (at most one message per task per hour, as on a worker; a limit does not use that hour). During `quiet_hours` incidents wait and go out when they end, if `/status` does not show the task moved on. The hub runs no assistant turn for them: a plain card with the worker, repo, likely cause and the end of the error, and **Retry**, **Switch provider**, **Cancel** and **Show log** buttons kept for that worker, so a tap is sent to it as a tap on its own task card (Retry and Cancel still ask Confirm there). The message carries a short `hw:` id per button, so a long task key keeps its buttons.

**The automatic retry.** With `auto_actions = ["retry_flake"]`, a failure that looks like an infrastructure flake is retried once per task: the hub sends `/retry <task>` to the worker that ran it over `POST /worker/chat`, the path and key of chat `/retry` (`[hub] command_token_file` on the hub, `[hub_report] command_token_file` on the worker), then taps the Confirm of the worker's answer the same way; it counts as retried only when the worker answers `retried <task>`, and only then does the card say so and the one retry of that task count as used. A second flake of the same task is not retried and is reported. Never for an issue-driven task (its hub lane retries it), a GitHub-sourced task, a task the worker's `/status` does not list (its source is unknown), a proof/test lane (by its key, or by its label as the worker's `/status` `proof` says) or a worker whose intake is paused, and only for a failure from a report that carried the hub's key: `POST /hub/report` takes no token, so a forged report can put a card in the chat but never run a task again. A failure is reported from inside its run, so the worker may still answer `task <key> is running`: the incident then waits for a later pass (at most 15 minutes) and is retried once the run lets go. A retry the worker refused or did not answer becomes the plain card with the reason.

**One message per incident.** A worker that runs watch itself (on, with a chat to tell) says `watch: true` in its heartbeat; the hub then leaves that worker's incidents to it, and the worker's watch cards keep riding to the hub's bot (#447 part 3). Each worker watch card carries the incident it is about (`incident: "<task>|<kind>"`): a card for an incident the hub told within the hour is answered stored and not sent again, and one the worker told first keeps the hub quiet for it. Both count only in a report with the hub's key (`[hub_report] command_token_file` on the worker), since a report needs no token and an unkeyed one could otherwise silence the hub's watch; a worker that runs watch itself should send that key. A report without the key also never changes the text or outcome of a failure that came with the key, so it cannot turn a code failure into a retried flake. Both fields are optional on the wire; an older hub ignores them and an older worker never sends them.

State is in the hub's `meta` table (`hub_watch.*`: incidents waiting, report times, the hourly slots, the one-retry marks, the last announced head per pull request), pruned after 7 days. Turning watch off (`/watch off` or the config) with incidents waiting sends the worker cards they took as they came.

## Security

Tokens stay on the host that holds them. The hub reads only `/status` (unauthenticated, tailnet only, already public to the tailnet; a worker can serve that one path and nothing else, see [hub-and-workers.md](hub-and-workers.md#worker-every-host-that-runs-tasks)) and writes only GitHub labels and an optional comment with its own token, and one Tincan ping. No `/mcp` call to a worker, no Funnel, no `0.0.0.0` bind.

`POST /hub/command` on the hub (chat `/drain`, `/undrain`, `/hosts`, `/hub cycles`, `/hub reassign` and `/hub reset` from a bot in another process) is off until `[hub] command_token_file` is set and then needs that key as a bearer token; it refuses a foreign browser `Origin`, reads at most 4 KiB and applies only those commands (reassign and reset take one `owner/repo` and an issue number, checked before anything is applied). Operating it: [hub-and-workers.md](hub-and-workers.md#drain-and-undrain-from-chat-on-a-split-host).

`POST /worker/chat` on a worker (task commands from the chat bot in the hub service, #447) is off until `[hub_report] command_token_file` is set and then needs that key as a bearer token (the hub sends the key in its `[hub] command_token_file`, only to an `https://` or loopback `status_url`); it refuses a foreign browser `Origin`, reads at most 16 KiB, runs only the task commands listed above, the listings and provider switches (`/tasks`, `/usage`, `/shadow`, `/repos`, `/providers`, `/enable`, `/disable`, `/doctor`, `/tokens`, `/diag`; #494: the same as its own bot would for that chat, a change still behind its own Confirm card; never `/config`), a reply to one of its task keys, or a tap on one of its own buttons, and answers a Telegram chat only when it is in the worker's own `[telegram] allowed_chat_ids`. It answers with the messages its bot would have sent; the hub's bot sends them. Kind `chat` (#447 part 3) carries chat with the assistant or one of its commands (never a task command, `/config` or another Control command). A worker's report (`POST /hub/report`) carries the same key as a bearer token when `[hub_report] command_token_file` is set and `hub_url` is `https://` or loopback; the hub keeps every button of the assistant's, watch's and items' messages in a report with its key, and, on a hub with `[hub] command_token_file` set, takes none of those messages from a report without it (heartbeat only; the worker sends them itself); a hub with no key set keeps only links, as before.

`POST /worker/task` on a worker (same-branch fix tasks queued by the hub's per-PR watch, #511) uses the same `[hub_report] command_token_file` / `[hub] command_token_file` bearer token, `https://` or loopback `status_url` check, and foreign-`Origin` refusal as `POST /worker/chat`, reads at most 64 KiB, and runs through the same `intake::create` / `target_branch` validation as `atr add --branch`.

`POST /hub/report` on the hub takes no token, like `/status`, and sits behind the same `Host` check. It accepts only a configured `[[worker]]` name, reads at most 64 KiB, bounds every stored field, refuses a request with a foreign browser `Origin`, and never changes a lane, a label or a task by itself: it stores one heartbeat row and asks for an early `/status` read. On a hub whose chat bot is on, the task alert cards a report carries (at most 1500 bytes of text each, control characters replaced) are posted to the hub's own chats with its own filters, as the worker would have posted them. A task reply a report carries (at most 3500 bytes of text) goes only to one of the hub's own `allowed_chat_ids`, a Slack DM or a `mention_channels` thread, and keeps only the task card's own buttons for that task (`tk`, `df`, `dl`, `rt`, `cn`, `pr`, `sp`) and https links; a tap on one is sent to that worker, which shows the card or asks Confirm. The cards and replies of one report stay under 32 KiB (the rest go with the next). A report never tells the hub which worker has a task key: that comes from the workers' `/status` and from a worker's own answer on `POST /worker/chat`. Without `[hub] command_token_file`, a forged report can therefore put text, and those task-card buttons, in the owner's chat under a configured worker's name, and nothing more; set the key to close that. **With `[hub] command_token_file` set, a report that does not present the key is a doorbell only:** it stores the heartbeat row and asks for the early `/status` read, and nothing else. It queues no `needs_attention` notice, posts no alert, reply, watch, prompt or login card, does not take, renew or release the upgrade lease, does not clear a pending drain-cancel (and gets none listed back), is not read by the hub's watch (a forged `fail` event raises nothing, and the stored `intake_paused` keeps its last keyed value), and the reply says `doorbell: true`, on which a worker keeps its task events, cards and cancel acks and sends them again with the next report (and logs once that the hub took no key; check `[hub_report] command_token_file`). #447 part 3: a report that presents the hub's `[hub] command_token_file` key as a bearer token (a worker sends it when its `[hub_report] command_token_file` is set and `hub_url` is `https://` or loopback) also keeps every button of the assistant's answers, watch cards, reminders and item questions it carries (any callback data of at most 64 bytes, kept by the hub for that worker, so a tap goes back to it with the key, as a `/worker/chat` answer's buttons do). Whoever holds that key can already send commands to the workers, so it adds no new power; on a hub with no key set a report keeps only https links on those messages, and a task reply keeps the task-card filter above. The report holds task keys, counts and slot numbers, no prompt text and no secrets. `hub_url` must be a plain base URL (no user, query or fragment), since it is shown in `/status`.

## Open follow-ups

- **Hub to worker is still by label.** Workers push task reports and heartbeats over HTTP (`POST /hub/report`, above), but the hub has no push to a worker: a hand-over is a GitHub label the worker's own poller picks up, so a start waits for that worker's `[github] poll_interval`. Tincan is not used for either direction (`src/tincan.rs` is send-only), and `[hub] listen_agent` stays parsed but unused.
- **Lane never started.** A hub-claimed lane whose worker never shows a task times out after `[hub] ack_timeout` (default 3m, checked at the status poll), is reassigned once with a `hub_events` record and `notify_agent` notice, or is released (`no ack`, label removed, urgent end-wake). Check `atr worker list` and the worker's `[[repo]] label`. A worker that holds the lane's task from a run that started before the assignment keeps the lane: it waits while that task is live and ends `failed` (`not run in this cycle`) once it rests (#363).
- **Remote retry on the same host.** A failed remote lane is moved, never retried on the same host (a retry would need a remote write path). With one worker only, a remote failure is final.
- **Repo-name matching.** The hub finds a lane's task by repo and issue number. The repo is the hub's `[[repo]] name`, the GitHub slug, or the name the worker's own `/status` `repos` row gives that slug, so the hub and a worker may name one GitHub repo differently (`atr` on the hub, `agent-task-runner` on the worker). A worker that reports no `repos` list (older atr) still needs the same name as the hub.
- **Both lanes on one worker run concurrently** (two tasks, subject to that host's `[host]` gate and provider limits); there is no ordering between them.
- Class labels may be the intake labels themselves (`proof_class_label = "atr:test"`, `coding_class_label = "atr:code"`). The claim keeps that label until the cycle ends, then removes it. The worker's `[labels.<name>]` is what picks the provider list. An issue with more than one class or intake label is not claimed.
- **No inbound Tincan start-work path.** atr has no inbound Tincan receive path for starting work either, so the app team cannot start work by Tincan. A future hub listener at `listen_agent` is where that would land.
