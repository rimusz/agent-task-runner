# Runbook: move a host to a hub service and a worker service

A host runs atr as two services:

| Service | launchd label (macOS) | systemd unit (Linux) | Role | Config |
|---|---|---|---|---|
| Worker | `dev.atr.serve` | `atr.service` | `ATR_ROLE=worker`: runs tasks | `~/.config/atr/config.toml` |
| Hub | `dev.atr.hub` | `atr-hub.service` | `ATR_ROLE=hub`: assigns work, runs none | `~/.config/atr/hub.toml` |

That pair is what `atr service install` sets up, also when the hub and its only worker are on the same machine. One process that is both (`atr service install --role both`) is still there, on request only.

This runbook moves a host that runs one process (`dev.atr.serve`, role `both`) to the pair. It is one command, with a backup and an undo. Label rules, slots and the end-wake are in [HUB.md](../HUB.md). Day-to-day hub commands are in [hub-and-workers.md](../hub-and-workers.md). To try a version before it is released, with a temporary hub and workers that never touch the live services, use the [pre-release hub rehearsal](PRE-RELEASE-HUB-REHEARSAL.md).

## Hosts

These names are an example fleet. They are not hardcoded in atr.

| Host | User | Before | After |
|---|---|---|---|
| `host-a` | `alice` | one `dev.atr.serve`, role `both` | `dev.atr.hub` and `dev.atr.serve` (worker) |
| `host-c` | `bob` | worker of host-a's hub | worker (`atr service install --role worker`) |
| `host-b` | `carol` | worker by day, off at night | worker (`atr service install --role worker`), only when awake and idle |

Hub assignment stays rule-based. atr does not call an LLM to pick a worker.

## What the command does

`atr service install` on a host that has no `hub.toml` yet:

1. **Checks, and stops if one fails. Nothing is changed.**
   - The worker is idle: no running task, no queued task and no open session (an `atr` / `atr ask` chat or an assistant turn that has not ended). A queued task counts because a restarted service starts it at once.
   - The hub in this process follows no open cycle (`atr hub cycles` prints `no open hub cycles`). The new hub starts on an empty state db and could not follow one. In-flight hub lanes are not carried over; the command refuses while any exist.
2. **Saves** to `~/.config/atr/split-backup/<UTC time>/`: `config.toml`, the service file (`dev.atr.serve.plist` or `atr.service`), and a snapshot of the state db. `shadow.env` is not copied. The idle check runs again after the snapshot, right before anything is changed.
3. **Writes `~/.config/atr/hub.toml`** from `config.toml`:
   - its own `listen` (the worker's port plus one, on loopback) and its own state db in its own folder (`<state folder>/hub/hub-state.db`);
   - its own log file (`atr-hub.log` beside the worker's);
   - `[hub] enabled = true`, every `[hub…]` table and every `[[worker]]` as they were. The entry with `local = true` becomes a normal worker reached at `http://127.0.0.1:<worker port>/status`. A host with no `[[worker]]` gets one, named after the host;
   - `[telegram]`, `[slack]`, `[selfheal]` and every `[[source]]` turned off, `[hub_report]` and `[host] runner_lock_path` removed. One bot token has one poller, and the bot stays with the tasks, on the worker.
4. **Edits `config.toml`** (the worker's):
   - `[hub] enabled = false`;
   - hub intake labels removed from each `[[repo]] label` of a repo the hub watches (a label that would be left empty becomes the worker's own `atr:<name>,atr:<name>:ios,atr:<name>:android`);
   - `[hub_report] hub_url` and `worker`, so the worker reports to the hub on this host.
5. **Stores a pause in the hub's state db before the hub starts**, when one applies (see [Pause](#pause)).
6. **Writes both service files and loads them, the worker first, the hub last.**
7. If a step from 3 on fails, puts every file back and reloads the old service.

Every edit is printed. `atr service install --dry-run` prints the same list and changes nothing.

When `hub.toml` is already there, the host is a pair: the command only writes and loads the two service files and changes no config. A worker service that already says `ATR_ROLE=worker` and is up is left running. A service file it replaces is kept as `<file>.bak` when it differs, so a hand-edited plist is not lost.

A host whose `[hub_report] hub_url` points at another machine gets the worker service only (it says so). Pass `--role worker` on such a host to make that explicit.

## Before you start

1. **The owner has agreed to the change window.** No atr command reports that.
2. **Versions.** `atr --version` on the host is the release that has this command (v0.1.76 or newer).
3. **A desktop session exists** for the user on a Mac. See [Headless Mac over SSH](#headless-mac-over-ssh).
4. **You know the pause state.** `atr status` prints `intake=on` or `intake=paused`. Next to it, `github=on`, `github=off` or `github=paused` is the GitHub label poller: `intake=on  github=off` means nothing is paused but `[github] enabled = false`, so no issue is picked up.

## Run it

```sh
atr --version
atr service install --dry-run     # read every line it prints
atr service install
```

If it refuses because the worker is busy, wait and run it again. `--force` skips the idle check and interrupts the task; it never skips the open-cycle check.

Remote workers (`host-c`, `host-b`), when awake and idle:

```sh
atr service install --role worker
```

That rewrites `dev.atr.serve` with `ATR_ROLE=worker` and changes no config. Add `[hub_report]` on the worker by hand if it is not there ([hub-and-workers.md](../hub-and-workers.md#worker-every-host-that-runs-tasks)).

### Pause

A hub claims intake labels as soon as it starts. The command stores the pause first, in the hub's own state db, so the hub reads it at start and claims nothing:

| Before the command | The hub starts | Resume the hub with |
|---|---|---|
| `atr pause` was stored (`intake=paused`) | paused | `ATR_CONFIG=~/.config/atr/hub.toml atr resume` |
| the host never had `[hub] enabled = true` | paused | `ATR_CONFIG=~/.config/atr/hub.toml atr resume` |
| a hub that was running and not paused | claiming | (nothing to do) |

The worker keeps its own stored pause; `atr resume` (default config) resumes the worker. To migrate without the new hub claiming anything, run `atr pause` first, then the command.

## Verify

```sh
atr doctor | grep services            # dev.atr.serve (worker) + dev.atr.hub (hub)
curl -fsS http://127.0.0.1:7420/health
curl -fsS http://127.0.0.1:7421/health
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr doctor
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker list
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr status      # hub heartbeats: mhost heartbeat 12s ago …
atr status                                              # hub report: as mhost to http://127.0.0.1:7421/hub/report — last ok 12s ago
```

Use the ports the command printed if they are not 7420 and 7421.

- `atr worker list` on the hub config shows this host's worker `up`, `running 0`, and `· heartbeat <N>s ago` with N under about 30.
- `· no heartbeat yet`: the worker has no `[hub_report]`, or its `hub_url` / `worker` is wrong. On the worker, `atr status` prints `hub report: … FAILING (…)` with the reason. A missing heartbeat does not block anything: lanes are still followed by the `/status` poll.

The hub's log must show the first-start lines and no old lane ([First start on an empty hub state db](#first-start-on-an-empty-hub-state-db)).

Then one test task, end to end. After `atr worker list` shows the worker `up`, have a human apply the intake label to one scratch issue in a repo the hub watches. The hub claims on its poll (`poll_interval`, default `60s`) and the worker shows the task within `ack_timeout` (default `3m`).

```sh
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr hub cycles
ATR_CONFIG="$HOME/.config/atr/hub.toml" atr worker list
atr status --running
```

Pass means: the cycle shows this host's worker, the worker shows the task, the task reaches a terminal state, and `atr hub cycles` no longer shows it open.

## First start on an empty hub state db

The new hub starts with an empty state db, while its workers still list old tasks on `/status`. The hub does not replay them: on its first good read of each worker it records every task that worker shows as history, opens no cycle for them and sends no end-wake ([HUB.md](../HUB.md#first-start-on-a-new-state-db)). Expect these lines in the hub's log and nothing else about old lanes:

```text
hub: started; no in-flight lanes in the state db
hub: new state db; tasks a worker already shows are recorded as history and not adopted or woken for (start once with --import-history to adopt them)
hub: first read of this worker; its existing tasks are recorded as history, no cycle or wake for them until their status changes worker=mhost tasks=13 in_flight=0
```

There must be no `hub: observed lane` and no `hub: end-wake sent` line for a task that was on a worker before the hub started, and `ATR_CONFIG=~/.config/atr/hub.toml atr hub cycles --all` prints no cycle for one. A recorded task is followed again once its status changes (it runs again), and tasks that start after the first read are followed as usual.

The state db the command creates for the hub holds one row, the stored pause. It has no lanes, wakes or events, so it still counts as new.

On v0.1.75 this was different: the first start adopted every task that was live or updated in the last 24 hours and sent end-wakes for them (#234). Do not pass `--import-history` during this migration; that flag asks for the old behaviour on purpose.

`atr hub reset` is not a way to quiet a hub after such a replay: it drops the issue's lane rows **and** its wake record, so a task that is still `needs_attention` on a worker can be adopted and woken for again on the next poll.

## Undo

```sh
atr service unsplit
```

It stops and removes the hub service, restores the saved `config.toml` and service file, moves `hub.toml` into the backup folder, and reloads the single process. It refuses while the worker has work in flight (`--force` interrupts it). It is not `atr rollback`, which restores the previous binary.

It leaves both state dbs as they are. It does not rewind GitHub labels the hub already wrote: when the hub still followed a cycle, the command names it, and the single process does not know that cycle. Re-apply the intake label to start it again.

## Move the chat bot to the hub service

`atr service install` leaves the Telegram and Slack bot in the worker service. On a host that is already split, one command moves it to the hub service:

```sh
atr service move-bot hub --dry-run    # read every line it prints
atr service move-bot hub
atr doctor | grep 'chat bot'          # telegram in the hub service (hub.toml), …
```

It moves every bot that is on in `config.toml`:

1. **Checks, and stops if one fails. Nothing is changed.** `hub.toml` exists, both files load, a bot is on in `config.toml`, and `hub.toml` names the same token (`bot_token_env`, `token_file`, `app_token_env`, `api_base`); another token would be another bot.
2. **Saves** both files in a new folder, `~/.config/atr/move-bot-backup/<UTC time>/config.toml` and `hub.toml`, with a `pending` marker. Every run has its own folder, so the files from before the first move stay there.

It prints this list and the backup folder before it writes anything.
3. **Writes `config.toml`** with `[telegram]` / `[slack] enabled = false`. The worker keeps the token settings and `allowed_chat_ids`: it uses them when it has to send a card itself and for the reply to the chat that started a task. The running worker reads its changed config within seconds; the command waits (up to a minute) until no process on the host holds the token's receiver lock.
4. **Writes `hub.toml`** with `enabled = true`, plus the keys of that table `hub.toml` does not have yet (keys it has stay as they are), and waits until the hub service has taken the lock.

So the bot is never on in both files. If the command is stopped between 3 and 4 (Ctrl-C, a closed SSH session), the bot is off in both files and the `pending` marker stays: run `atr service move-bot hub` (or `worker`) again and it turns the bot on in its target (`… is already off (an earlier move stopped …; this run finishes it)`). The marker remembers when step 3 wrote `config.toml`: once that file was edited or copied back by hand, it is stale and turns nothing on, and the command says so and names its folder. A bot that was already on in `hub.toml` too is turned off in `config.toml` without waiting: the command exits 0 at once, and the worker lets go at its next config read (within seconds, plus its current poll). No service is restarted and no task is interrupted, so it does not wait for an idle worker. The lock checks need the token: in this shell's environment, in `shadow.env` beside the config, or in `[telegram] token_file`. When it cannot read it, it says the handover was not watched; check the hub's log.

Two warnings it can print; with either it exits 1 (the files are moved all the same):

- `a process on this host still received for the … token …`: the worker did not let go (it did not read its config again). The files are already moved; the lock keeps the hub from receiving until the worker lets go. `atr service restart --only worker` when the worker is idle.
- `no process took the … token …`: the hub service is not running, or it has no token in its environment (the services read `shadow.env` only at start). `atr service restart --only hub`; that never interrupts a task.

Then give the hub and each worker the key the hub's bot hands work to them with (the command does not write it; it ends with a `note:` when `hub.toml` has none):

```sh
openssl rand -hex 32 > ~/.config/atr/hub-command.token && chmod 600 ~/.config/atr/hub-command.token
# hub.toml:     [hub] command_token_file = "~/.config/atr/hub-command.token"
# config.toml:  [hub_report] command_token_file = "~/.config/atr/hub-command.token"
#               (a worker on another host: a copy of the key there, and an https:// hub_url)
atr doctor | grep 'chat bot'          # no `chat bot key` warning once both name the same key
```

Hub commands (`/workers`, `/drain`, `/hosts`, …) and the workers' alert cards work without it; task commands, chat with the assistant and `/watch` answer `Set [hub] command_token_file …` until it is there. A running service reads the changed config within seconds.

What the bot in the hub does is in [hub-and-workers.md](../hub-and-workers.md#the-chat-bot-in-the-hub-service): hub commands there, task commands to a worker, and the assistant and `/watch` to the assistant's worker ([the assistant through the hub](../hub-and-workers.md#the-assistant-through-the-hub)). After the move, turn `[telegram.assistant]` (and the agent, items, automations, skills you use) on in the `config.toml` of the worker that runs the assistant, not in `hub.toml`; rollback (`move-bot worker`) puts the assistant back in that worker's own bot.

### Roll back the bot move

```sh
atr service move-bot worker
```

The same steps the other way: off in `hub.toml` first, then on in `config.toml`, waiting for each side, with its own backup folder. To go back to the exact files from before the first move instead, copy `config.toml` and `hub.toml` from the oldest folder under `~/.config/atr/move-bot-backup/` back while the services run (they read a changed config within seconds), and check that `atr doctor` shows no `chat bot` failure.

`atr service unsplit` (one process again) restores the `config.toml` saved at the split, where the bot is on; it does not need the bot moved back first.

## Upgrades and restarts after the move

`atr upgrade` and `atr service restart` manage both services. No `launchctl` by hand.

- They restart the **worker first and the hub last**.
- They refuse while the worker has running, queued or open-session work, and then touch nothing. `atr upgrade` checks before it downloads.
- `atr service restart --only hub` restarts just the hub. That never interrupts a task: lanes are in the hub's state db and the hub goes on following them.
- `atr upgrade --no-restart` swaps the binary and restarts nothing; `atr service restart` later does it when the worker is idle.
- `atr service restart --force` restarts a busy worker. It interrupts the task: atr ends its agent CLI, and the next start queues the task again on the same worktree (`interrupted by atr restart; resuming`). Look at `atr status` afterwards: a task that was not resumed shows `failed` or `needs_attention` ([CONFIG.md](../CONFIG.md#serve-restart-recovery)).
- `atr service upgrade` writes the two service files again when a new atr changed what goes into them, and reloads the ones that changed, in the same order and with the same check. It keeps role and config, keeps the old file as `<file>.bak` and saves both state dbs to `~/.local/share/atr/service-upgrade-backup/` first. `atr service uninstall` removes the `.bak` copies with the services.

Order across hosts, as before: drain each worker, wait until it is idle, `atr upgrade` on it, undrain, and upgrade the hub host last ([hub-and-workers.md](../hub-and-workers.md#upgrade-order)).

Do not pass `--legacy-label dev.atr.serve` or `--legacy-label dev.atr.hub`. That flag boots out the label it is given and deletes its plist; atr refuses both names.

## A host that was split by hand

A host that already has `hub.toml` and a hand-made `dev.atr.hub` plist (the hub host, before this command existed):

```sh
atr service install --dry-run
atr service install
```

It changes no config. It writes both plists (`ATR_ROLE=worker`, `ATR_ROLE=hub`) and loads them, the worker only when idle. The hand-made files are kept as `dev.atr.serve.plist.bak` and `dev.atr.hub.plist.bak`; copy any extra environment variable they had into the new plist by hand.

If it prints `the hub's state_db … is in the same folder as the worker's`, move the hub's state db into its own folder: stop the hub (`atr service uninstall --only hub`), move `hub-state.db` (with its `-wal` and `-shm` files) to `~/.local/share/atr/hub/`, set `state_db` in `hub.toml`, then `atr service install --role hub`. atr keeps other files beside a state db. An atr older than v0.1.76 running as a hub would treat the worker's runner-lock files there as abandoned and stop the worker's processes (see [Known risks](#known-risks)).

## Headless Mac over SSH

The services are LaunchAgents with `LimitLoadToSessionType = Aqua`. They live in the user's desktop session, the launchd domain `gui/<uid>`, because the provider CLIs (Cursor above all) read the login keychain and only that session has it unlocked.

That domain exists only while the user is logged in at the desktop. On a Mac with no screen:

1. **Make the desktop session exist.** Turn on automatic login for the user (System Settings, Users & Groups; macOS does not offer it with FileVault on), or log in once through Screen Sharing and leave the session logged in. After a reboot without automatic login there is no session until someone logs in, and nothing of atr runs until then. Check it:

   ```sh
   defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser
   ```

   It prints the user name when automatic login is on (on `host-a`: `alice`), and an error with exit 1 when it is off. `atr doctor` reads the same key and warns with a `desktop login` line when the installed plists are Aqua-only and it is off ([INSTALL.md](../INSTALL.md#headless-mac)).
2. **Check it, from SSH:**

   ```sh
   launchctl print "gui/$(id -u)" | head -8
   ```

   A session prints `type = login` and `creator = loginwindow[…]`. Without one it prints `Could not find domain for user gui: <uid>`.
3. **Run the atr commands from SSH.** `atr service install`, `atr service restart` and `atr upgrade` call `launchctl bootstrap gui/<uid> <plist>` and `launchctl kickstart gui/<uid>/<label>`. They name the desktop domain, so the service starts inside the desktop session whichever shell ran the command. You do not need a Terminal window on the Mac's screen for these.

   Checked on the hub host (`host-a`, user `alice`, automatic login, `gui/502`) on 2026-12-04, for #234: a LaunchAgent bootstrapped over SSH ran with `managername = Aqua` (`launchctl print "gui/$(id -u)/<label>" | grep -i managername`), and a throwaway Aqua LaunchAgent bootstrapped over SSH could reach the login keychain (its keychain probe exited 44, item not found, so the keychain was reachable and not locked).
4. **Check the services:**

   ```sh
   launchctl print "gui/$(id -u)/dev.atr.serve" | grep -E 'state|pid|last exit'
   launchctl print "gui/$(id -u)/dev.atr.hub"   | grep -E 'state|pid|last exit'
   ```

What does not work over SSH:

- **`atr serve` typed into the SSH shell.** That process belongs to the SSH session, where the login keychain is locked. Cursor and any CLI that keeps its sign-in in the keychain look signed out. Only use it for a throwaway config.
- **Sign-in checks from SSH.** `atr doctor` skips the CLI version probes over SSH (`version skipped over SSH (keychain locked)`) and shows what the service recorded at start. A provider that looks signed out in an SSH shell can be fine in the service.
- **A first sign-in.** A CLI that has never been signed in on the host needs its login done in the desktop session (Screen Sharing), once.

When `launchctl bootstrap` fails:

| Message | Meaning |
|---|---|
| `Could not find domain for user gui: <uid>`, or `125: Domain does not support specified action` | Usually no desktop session for this user. Step 1. |
| `5: Input/output error` | Usually the label is still loaded. atr boots it out, waits for it to go and tries the bootstrap up to three times a few seconds apart (on the hub host on 2026-12-04 a bootstrap straight after a bootout returned rc 5 and the same line a few seconds later worked); if you ran `launchctl` by hand, run `launchctl bootout gui/$(id -u)/<label>`, wait a few seconds and try again. Also check the file with `plutil -lint <plist>`. |

A service that loads and exits at once writes its reason to `~/Library/Logs/atr.boot.err` (worker) or `~/Library/Logs/atr.hub.boot.err` (hub).

## Known risks

- **The dashboard address changes.** In role `worker` the worker's port serves only the worker's own small page, and only to the machine itself (`http://127.0.0.1:<port>/`); the hub's port serves the one dashboard for every worker. Whatever Tailscale Serve maps to the worker's port keeps `/status`, `/mcp` and the write routes, but `/` there answers 404. Put the hub's port on the tailnet too (for example `tailscale serve --bg --https=8443 http://127.0.0.1:7421`) and set `[dashboard] public_url` to that address in `hub.toml`. Telegram `/ui` sends it: a bot in the worker service reads the link from the `hub.toml` beside its own config, and a bot in the hub service from its own. On the host itself `atr ui` opens the hub dashboard and says so. The queue, usage and logs are on the hub's page from then on, also on a host that never ran a hub; `[dashboard] worker_page = true` in `config.toml` keeps the old full page at `/machine`, local only. See [hub-and-workers.md](../hub-and-workers.md#who-serves-what).
- **Telegram and Slack stay on the worker** until you move the bot. `/status`, `/add`, `/code` and task cards work as before. The hub commands in chat (`/workers`, `/drain`, `/undrain`, `/hosts`, `/hub cycles`, `/hub reassign`, `/hub reset`) work from that bot only with the key in `[hub] command_token_file` and `[hub_report] command_token_file` (the fallback, [hub-and-workers.md](../hub-and-workers.md#drain-and-undrain-from-chat-on-a-split-host)); without it `/hosts` shows the bot's own process with a note and `/drain` changes nothing. Use the CLI with `ATR_CONFIG=~/.config/atr/hub.toml`, or move the bot to the hub with `atr service move-bot hub` ([above](#move-the-chat-bot-to-the-hub-service)), the recommended layout. A bot in the hub service runs the hub commands and sends the worker's task alert cards (the worker leaves them to it), and hands task commands to the workers when `[hub] command_token_file` and each worker's `[hub_report] command_token_file` are set ([hub-and-workers.md](../hub-and-workers.md#task-commands-through-the-hub)), and chat with the assistant, its commands and `/watch` to the worker that runs the assistant, with that worker's config, memory and workspace ([the assistant through the hub](../hub-and-workers.md#the-assistant-through-the-hub); turn `[telegram.assistant]` on in that worker's `config.toml`, and set `[hub] assistant_worker` to choose it). Never enable one bot token in both files: the second service to start finds the token's lock taken, does not poll, and logs `another atr process on this host already receives for this bot token`. `atr doctor` fails its `chat bot` line when that is so.
- **A `hub.toml` written by hand needs every `[[provider]]` table.** The hub never runs a provider, but it loads the same config as a worker, and that load refuses a file with none: `atr serve` exits at start, and so does every command run on that config, with `config has no [[provider]] entries; order must be set in TOML`. The command writes `hub.toml` from `config.toml`, so the tables are there. Check a hand-written one with `ATR_CONFIG=~/.config/atr/hub.toml atr providers`.
- **Hub commands need the hub config.** `atr worker …` and `atr hub …` with the default config read `config.toml`, where the hub is now off. Use `ATR_CONFIG=~/.config/atr/hub.toml`. `atr upgrade`, `atr service restart` and `atr service install` work the same with either config.
- **`atr pause` pauses the process whose config you pass.** After the move, `atr pause` pauses the worker's own intake; `ATR_CONFIG=~/.config/atr/hub.toml atr pause` pauses the hub.
- **The hub's state must not share a folder with the worker's.** atr keeps runner-lock reap files beside the state db. Before v0.1.76 a hub-role process read them, found none of those tasks in its own db, and stopped the processes they named: the worker's. This only happens when the worker sets `[host] runner_lock_path`. From v0.1.76 a hub-role process never reaps or clears a runner lock, and the command gives the hub its own folder.
- **Heartbeats need `[hub_report]` on the worker.** The command writes it for the worker on the hub's host. Remote workers need it written by hand. Without it the hub follows that worker by polling alone.
- **Ack timeout is coarse without reports.** The ack is checked at the status poll, so for a worker without `[hub_report]` the wait is `ack_timeout` rounded up to the next poll (default `3m` and `2m`).
- **Load gate can refuse the test task** with `hub waiting: … no worker under limits` even when the move is fine. Read `ATR_CONFIG=~/.config/atr/hub.toml atr status` before calling it a failed migration.
- **host-b asleep** is normal. Do not wake the machine for this.
- **Secrets.** `shadow.env` stays on the host and is not copied into the backup. Both services read it through `atr-serve.sh`. The service files hold no tokens.
