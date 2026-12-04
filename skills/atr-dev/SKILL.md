---
name: atr-dev
description: Develop atr itself (rimusz/agent-task-runner) — repo map, build/test/lint, adding config keys, CLI commands and dashboard changes, docs to update, PR flow and the release rule. Not for operating an installed atr (that is the `atr` skill).
---

# atr-dev

For agents and contributors changing the atr source. To *operate* an installed atr, use `skills/atr/SKILL.md` instead.

atr is a single Rust binary (`atr`, edition 2021, MSRV 1.89) that runs as a long-lived service and drives official agent CLIs (claude, grok, cursor, codex, gemini, opencode) on subscription plans.

## Repo map

| Path | What |
|------|------|
| `src/main.rs` | CLI entry, clap subcommands, dispatch |
| `src/tui/` | `atr tui` / `atr ask` in-process session (`cli-<name>` keys); ratatui host + provider slash proxy |
| `src/lib.rs` | module list |
| `src/config.rs`, `src/config_edit.rs` | `~/.config/atr/config.toml` schema + defaults; in-place edits (`atr config set`, `atr driver set`, …) |
| `src/providers.rs`, `providers_edit.rs`, `presets.rs`, `opencode_cfg.rs`, `detect.rs` | provider kinds, presets, CLI detection/versions |
| `src/scheduler.rs`, `runner.rs`, `task.rs`, `plan.rs`, `review.rs`, `verify.rs`, `worktree.rs`, `handoff.rs` | task lifecycle: plan → run in worktree → review/verify |
| `src/shadow.rs`, `github.rs`, `github_auth.rs`, `gh_token*.rs` | GitHub shadow mode, labels, gh wrapper, per-owner tokens |
| `src/telegram*.rs`, `notify.rs`, `tincan.rs` | Telegram bot/assistant, health, alerts, `[notify] command` hook, `[notify.tincan]` Agent Tincan pings (optional, off by default: `enabled` defaults to false; with it off atr never runs `tincan` and doctor shows `tincan disabled`) |
| `src/http.rs`, `dashboard.rs`, `dashboard.html`, `mcp.rs` | HTTP API, read-only dashboard (`dashboard.json`), MCP server |
| `src/shared_config.rs` | opt-in hub-owned shared config (`[shared_config]`): `Published::from_config` (class lists, hub-routed repos, worker labels, content-hash version), `GET /shared-config` on the hub, worker `pull_loop` + cache file beside the state db, `overlay` applied in `load_config` (never rewrites the file; only class `providers`/`strict`/`priority`, repo `notify_agent` and label), `drift_of` for `atr worker list` / dashboard, class-list edits. Telegram side in `src/telegram/shared_cmds.rs`; `tests/shared_config.rs` runs a hub and a worker over real HTTP |
| `src/served.rs` | what `atr status` reads from the serving process (#252): the hub's placement view (`hub_placement`, `hub_routing`) is in the memory of `atr serve`, so on a hub the command GETs its own `listen` `/status` (`fetch`), takes only `served::KEYS` (`overlay`) and prints `hub workers: unknown (…)` when nothing answers (`hub_lines`). Only `app::snapshot_for_command` calls it, and only with `[hub] enabled`; in-process callers (`format_status_table*`, Telegram, MCP) keep their own memo. A new `/status` field that lives only in process memory goes into `KEYS`. Tests: `served::tests`, `app::tests::status_command_on_a_hub_*`, and `tests/hub_dashboard.rs` runs the real `atr status` beside a running hub |
| `src/doctor.rs`, `service.rs`, `upgrade.rs`, `init.rs`, `skill.rs`, `plugin.rs` | doctor checks, launchd/systemd service, self-upgrade, init, skill install |
| `src/service.rs`, `idle.rs`, `split.rs` | the two user services of a host (#231): `service::Pair` (worker `dev.atr.serve` / `atr.service` on `config.toml`, hub `dev.atr.hub` / `atr-hub.service` on the `hub.toml` beside it), `ATR_ROLE` in the plist/unit, `InstallRole` (`split` default, `both`, `hub`, `worker`), restart order (worker first, hub last) and `worker_gate`. `idle::busy_of` is the gate: running, queued and open-session work, read from the state db. `split::install` moves one process to the pair (`plan` is pure: derives `hub.toml` and the worker edits with `toml_edit`), with a backup under `split-backup/` and `split::rollback` (`atr service unsplit`). Platform calls go through `service::Ops` (`SystemOps` = launchctl/systemctl; tests use `service::testing::RecOps`), so no test loads a service. `SystemOps` refuses the live names (`dev.atr.serve`, `dev.atr.hub`, `atr`, `atr-hub`) when `$HOME` is not the user's passwd home (`foreign_home_refusal`): a temp `HOME` never reaches a live service. To try real launchd loading, use a temp `HOME` **and** a non-default `--config` (labels `dev.atr.serve.<8 hex>` / `dev.atr.hub.<8 hex>`). A hub-role process never reaps or clears a runner lock (`runnerlock::maintain_for` / `status_for`) |
| `src/db.rs`, `usage.rs`, `quota.rs`, `plan_usage.rs`, `gc.rs`, `logrotate.rs` | SQLite state, usage/quota, read-only vendor plan meters, cleanup |
| `src/bootlog.rs` | the service's stderr file (#263): launchd appends a LaunchAgent's stderr to `StandardErrorPath` (`~/Library/Logs/atr.boot.err`, `atr.hub.boot.err`) and never rotates it, and the console layer of `logrotate::init_tracing` copies every log line there. `trim_file` cuts a regular file over `MAX_BYTES` (1 MiB) in place and keeps its last part as `<file>.1`; it needs the handle open for append (a cut under a plain write handle would leave a hole) and finds the path from the handle (`F_GETPATH` on macOS, `/proc/self/fd` on Linux, `ATR_BOOT_LOG` as a fallback). `main.rs` calls `trim_at_start` as the first thing in `Cmd::Serve`, before the config is read, then `spawn_watch` (once a minute). `contrib/atr-serve.sh` does the same in `sh` for the file in `ATR_BOOT_LOG`, which the plist sets beside `StandardErrorPath` (keep the two the same path; `service::parse_installed` reads it as `Installed::stderr`). `doctor::boot_log_check` warns over `WARN_BYTES`. Tests: `src/bootlog.rs`, and `tests/boot_log.rs` (the real `atr serve` and the real launcher, each with stderr appended to a file in the temp dir) |
| `src/lessons.rs` | per-repo lessons: scrubber, `## Repo lessons (atr)` block (variable tail only, first runs, worker roles), export; automatic reflect (signal mapping, hidden `<key>-reflect` task, JSON parse, dedupe, ttl). Fake CLIs answer reflect runs from `fake/reflect.json` |
| `src/poolslots.rs` | worktree pool slots an operator can see and release (#212): `pool_block` (who holds every slot a task could use, and why; the scheduler's `pick_with_slots` calls it before the claim and falls back to the next allowed provider), `atr slots` list, `atr slots release` (saves work under `refs/atr/leftover/...` via `worktree::release_slot_tree`, then `Db::release_parked_slot`). `[cache] slot_ignore_untracked` is applied process-wide by `worktree::set_slot_ignore_untracked` in `Shared::from_config` / `reload` |
| `src/proof_target.rs` | what a proof lane tests on GitHub (#235): `item_for` (only `slots::is_proof_lane` tasks with a repo slug and a number), `lookup` (`gh api repos/<slug>/issues/<n>`, then `pulls/<n>` for an open pull request), `ensure_head` (`git fetch <remote> refs/pull/<n>/head`), `decide` -> `Start::Refuse` / `At(head)` / `Base`. `scheduler::execute` calls it before any worktree is touched: a merged or closed item ends the task `cancelled` with the reason in `result_text` (no run, no notify), an open pull request resets the tree to its head and `worktree::record_proof_start` keeps that commit under `refs/atr/proof-start/<key>` so `verify` (`worktree::baseline_rev`) compares test files with it. Every `gh` or fetch error means `Base` plus a log line, never a failed task. `verify::base_branch_moves` drops test files the base branch itself changed, and `TestRestore` checks files out through its own index file so nothing is staged. A test with a proof key (`-ios` / `-android`) and a `[[repo]] github` slug must set `[github] cli` to a fake, or it runs the real `gh`. Tests: `src/scheduler/proof_target_tests.rs` (real `run_claimed`, fake `gh`, a bare remote with `refs/pull/7/head`) |
| `src/compare.rs` | compare mode: parent (role `compare`) + arms `K-a`/`K-b` (role `arm`, own hardened worktree via `worktree::ensure_worktree_no_push`, strict pin). `after_arm` judges once both arms are terminal (`judge` is pure; `diff_stats`, `promote`, `cleanup_loser`), `add` validates for the CLI, `show_text`/`show_json`. Strict pin lives in `scheduler::pick_provider` / `handle_failover` / `fail_strict_arm`. `tests/compare.rs` covers failover paths and judge outcomes; fake CLIs do `edit_lines` (lines from `fake/<cli>.lines`), fake gh accepts `pr create` when `fake/gh-allow-pr` exists |
| `src/hub_report.rs` | worker -> hub push (#211): `[hub_report]` settings, the worker's `report_loop` (diffs its task table every 2s into `queue`/`start`/`finish`/`fail` events plus a heartbeat; `Reporter::step`/`settle` are sync and tested without a network), the hub's `receive` behind `POST /hub/report` (stores `hub_heartbeats`, then `Shared::hub_link.push()` so `hub::run_loop` runs `outcome_tick_pushed`, which never counts a miss), and the heartbeat views for `/status`, `atr worker list`, `atr status` and doctor. A report never decides a lane: outcomes come from `/status` only, which is why the route takes no token. `tests/hub_heartbeat.rs` runs a hub and a worker over real HTTP, kills the hub mid-lane and restarts it on the same state db |
| `src/hub/`, `hub_config.rs`, `hub_cmd.rs`, `worker_cmd.rs`, `hostcaps.rs` | opt-in hub mode (`docs/HUB.md`): pure `decide`/`view_for`/`lane_outcome` plus `Hub` over `GhApi`/`StatusApi`/`Actions` traits (mocked in tests; no network), `[hub]`/`[[worker]]` config (`ack_timeout`, `cycle_max_age`), `atr worker list/add/remove/drain`, `atr hub cycles/reset`, `/status` `runner_lock` + `capabilities`. Hub dashboard: `src/hub/dash.rs` (pure `build` over cached worker `/status` reads, `Shared::hub_view`; tests in `src/hub/dash/tests.rs`) and `src/hub_dashboard.html`, served at `/` + `/hub.json` on a hub; `dashboard::surface` decides what each role serves; `tests/hub_dashboard.rs` runs the real `atr serve` in each role. Tables `hub_lanes`, `hub_wakes`, `hub_notes`, `hub_events`, `hub_baseline` in `src/db/hub.rs`. First start on a new state db (#234): `src/hub/baseline.rs` records what each worker already shows on its first good `/status` read, `adopt_observed` skips a recorded task until its status changes, `atr serve --import-history` (`hub::import_history`) opts out; hub unit tests use `rig()` (a hub that ran before) or `new_rig()` (empty state db); `tests/hub_first_start.rs` runs a hub and a worker with leftover tasks over real HTTP. Ack timeout reassign/release + notify, cycle max age expiry, label/head-SHA supersede, `atr serve --role hub\|worker\|both` (`app::Role`), Telegram `/workers` `/worker` `/hub cycles\|reassign\|reset` in `src/telegram/hub_cmds.rs`. Repo -> worker routing: `[hub.allowed_workers]` (repo name, slug or class keys; `Config::hub_allowed_problems`), `policy::watch_gap` (a worker must watch its hand-over label on that repo, read from its `/status` `repos`), `Config::poll_labels` (the hub host's poller leaves hub intake labels of a hub-routed repo alone). `tests/hub_routing.rs` runs a hub and workers in process over the stateful fake gh `tests/fixtures/fake-gh-hub.sh`. Operator docs: `docs/hub-and-workers.md`, skill `skills/atr-hub-ops/SKILL.md` |
| `src/hub/mod.rs` `GhState`, `GhSeen` | merged/closed issues (#233): `GhApi::state` (`io::gh_state_args`, one `gh issue view --json number,state`), `Hub::gh_state` (one read per issue and tick through `Hub::gh_seen`; build a `Hub` per tick with `GhSeen::default()`), `drop_if_closed` before every retry, move, expiry and wake, `drop_closed_cycles` on the scheduled pass only, `adoptable` for `adopt_observed` (closed answer kept `CLOSED_RECHECK_MINS` in `hub_notes` kind `gh_closed`). An `Err` from `state` is never "closed". Tests: `src/hub/tests/closed.rs` (mock) and `tests/hub_routing.rs` over `tests/fixtures/fake-gh-hub.sh` (`close <repo> <n> [merged]`, `reopen`) |
| `src/hub/placement.rs` `WaitSay` | hub log volume (#255): `Memo::say_wait` decides what the log says about a wait the hub meets on every intake poll: `Started` / `Changed` / `Reminder` (one per `WAIT_REMIND`, 10 minutes) are INFO, `Quiet` is DEBUG. `Hub::log_wait` (`hub: waiting`) and `Hub::log_cycle_open` (`hub: cycle still open; not claiming again`) go through it; `clear_wait` and `retain_waits` forget a wait that ended. A new per-poll hub line goes through `say_wait` too. Tests: `src/hub/tests/wait_log.rs` (captures the log; `Memo::advance` moves the clock) |
| `tests/` | integration tests (`e2e.rs`, `init.rs`, `readme.rs` docs checks, `release_decide.rs`, shell tests, `fixtures/` fake CLIs), `run-isolated.sh` (the cargo runner, see "Test isolation") and `isolation.rs` (its tests) |
| `contrib/` | service units, `release-decide.sh`, `next-version.sh` |
| `docs/` | user docs (CONFIG, HOW-IT-WORKS, TROUBLESHOOTING, USAGE, INSTALL, DESIGN, RELEASING, …) |
| `skills/atr/SKILL.md` | operator skill, embedded in the binary via `include_str!` (`src/skill.rs`) |
| `plugins/atr-operator/` | Agent Plugin; its `skills/atr/SKILL.md` must stay byte-identical to `skills/atr/SKILL.md` |
| `skills/atr-dev/SKILL.md` | this file (canonical); agent dirs symlink to it |

## Build and run locally

```sh
cargo build                       # debug
cargo build --release             # target/release/atr
./target/debug/atr --version
./target/debug/atr doctor
```

Use a throwaway config/home when trying the service so you do not touch a real install (`ATR_SKILL_HOME` redirects skill installs). Never put secrets in config or commits; secrets live in `~/.config/atr/shadow.env`. gitleaks runs in CI.

## Test, lint, format (same as CI)

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all -- --test-threads=4
cargo test --test readme          # docs checks only (README.md, docs/*.md)
sh tests/release-decide.sh        # release version rules
sh tests/skills-sync.sh           # skill copies/symlinks have not drifted
shellcheck -s sh -S error install.sh contrib/*.sh tests/*.sh
cargo deny check                  # licenses/advisories (CI: deny job)
```

### Test isolation (#229)

A test run must not touch the user's real home or the checkout. Three things enforce it:

- `.cargo/config.toml` starts every test binary through `tests/run-isolated.sh`. It gives the binary a new empty `HOME` (removed afterwards), so a test that leaves `state_db` or another `~` path unset cannot find the pid file or state db of a live `atr serve`. It also fails the binary, even when all its tests passed, if `README.md` changed or `ATR_A.md`, `ATR_B.md`, `ATR_NEW.md` or `NOTES.md` appeared in the checkout. `cargo run` goes through the same script and is passed on untouched (the binary named `atr`).
- In a unit-test build `util::sighup_daemon` sends nothing: it records the pid in `util::SIGHUPS_NOT_SENT`. Integration tests link the normal build, where the signal is real: there the empty `HOME` is what keeps a default pid file out of reach.
- The fake CLIs (`tests/fixtures/fake-agent.sh`, `fake-gh.sh`) keep their state in the `fake/` folder beside the harness `bin/` (or `$ATR_FAKE_DIR`) and refuse to run without one. An edit mode (`edit_success`, `edit_stall`, `edit_lines`, ...) changes files only under `<test temp dir>/work/` (`in_harness_worktree`). atr runs side calls such as `grok usage <sid>` from the test's cwd, which is the checkout: there every edit mode answers like `success`. A new edit mode starts with the same `in_harness_worktree` line.

The fake CLIs answer like the real ones where atr depends on it (#256, `tests/fake_clis.rs`): the stateful `fake-gh-hub.sh` answers `gh api repos/<slug>/issues/<n>` with an issue object in the fixture's state (`open`, `closed`, or `closed` plus `pull_request.merged_at` for a merged one; `pulls/<n>` only for a merged one, anything unknown is a 404), so a worker's proof-lane check (`proof_target`) runs against it; the fake `grok` answers `grok usage <sid>` at once with one JSON object in Grok Build's shape, whatever the behaviour file says (a lookup must never sleep, hold or stall like a run); `fake-tincan.sh` is `/bin/sh` and must stay free of `printf` formats that start with `-` (macOS `sh` takes them for options).

`tests/isolation.rs` covers the runner and the fake CLIs. `service::home_is_real()` is checked by a unit test, by `tests/isolation.rs` and by `Harness::with_providers`, so a run that bypasses the runner (a test binary started by hand or from a debugger) fails with a message instead of working on the live install: set `HOME` to an empty temp dir for such a run. In a new test that edits a config, still set `state_db` inside the test's temp dir.

Known flaky: none. Root-caused and fixed (do not reintroduce):
- `app::tests::status_table_is_human_not_json` saw another test's `plan_usage` `CACHE` (`seven_day 4.0` → `5h 1% · 7d 4%` instead of `usage: not reported`). Hold `plan_usage::TEST_CACHE_LOCK` for the whole body of every test that calls `cache_put`/`cache_clear` or asserts an empty or filled cache, and `cache_clear()` inside that lock when the test expects empty.
- `ETXTBSY` ("Text file busy") when a test writes a script and execs it while another thread forks: spawn scripts through `util::retry_exec_busy` / `util::output_retry_busy` (production does too).
- Read-then-write status races with the scheduler: use atomic conditional updates (`Db::queue_unless_running`, `claim_task`), never `get_task` + `set_status`.
- HTTP handlers that reject before reading the request body must drain it first, or the client can get RST and lose the response body.
- Tests use their own temp dir for every path (no shared `/tmp/...` files), `127.0.0.1:0` ports, and wait on conditions (`Harness::wait_until`) rather than fixed sleeps.
- `runnerlock` test cleanup must not `SIGKILL` a pid it stored earlier unless `owner::owner_alive` still matches the start token captured when that process was spawned. Parallel tests reuse pids quickly; a bare kill made `probe::tests::probe_cases` die with "killed by signal" and `heartbeat_reaps_setsid_orphan_after_lock_dir_is_gone` return `failed` (signal exit) instead of `stalled`.
- A test that kills a script on a timer and then reads what it printed must not assume the script started inside a short budget: `doctor::tests::tincan_ping_queued_slow_is_ok_and_refused_or_unknown_warns` gave a freshly written script 450ms and failed on a loaded host (#230). Have the script write a marker file after its output, judge only a run that left the marker, and repeat a run that did not with a longer budget. A script that exits by itself can simply get a long budget.
- A port that was just listening is not a closed port: `idle::tests::listening_sees_a_bound_port_and_not_a_closed_one` dropped its listener and asked for the same port again, but a child that another test thread forks while the listener is open (`Command::spawn` with `pre_exec`) holds a copy of the listening socket until its exec, and for that moment the port still accepts (#276). A test that needs a closed port takes one that never listened: the local port of a client connection it keeps open.

- A test that "kills" an in-process atr by aborting its tokio tasks must also wait for work already on the blocking pool (`spawn_blocking` is not cancelled by an abort): wait until `Arc::strong_count` of that node's `Shared` is back to the test's own handle before changing what the dead node could still read. `tests/hub_heartbeat.rs` failed on macOS CI because a hub pass that outlived the abort sent the end-wake while the hub was meant to be down.

If a test fails intermittently, find the cause; do not add sleeps, bump timeouts or `#[ignore]` it.

CI (`.github/workflows/ci.yml`): docs-only diffs (`docs/`, `*.md`, LICENSE) skip the Rust jobs and run just the readme test; code diffs run fmt, clippy, tests on Linux + macOS, deny, coverage, cross builds. gitleaks and release-rule always run.

## Making changes

- **Config key:** add to the struct in `src/config.rs` with a serde default so old configs still load; unknown/removed keys must be ignored with an info line, never a hard error. Add edit support in `config_edit.rs` if settable. Document it in `docs/CONFIG.md` (tests/readme.rs checks CONFIG.md). A hub key (`[hub]`, `[hub.*]`, `[[worker]]`, `[hub_report]`, `[shared_config]`, `[dashboard]`) also needs a line in a ```toml block of `docs/CONFIG.md` and a commented example line in `config/example.toml`, under the hub.toml part or the worker part (#259): `tests/readme.rs` compares the two files both ways, checks every field of those structs (`config::hub_table_fields`) has an example line, and loads the example with each part uncommented. A new hub table is added to `hub_table_fields`. `atr init` cuts the example at the first `[[provider]]`, so examples go above the provider blocks and never spell that header.
- **CLI command:** add the clap subcommand in `src/main.rs`, logic in its module, `--json` output where status-like. Document in `docs/USAGE.md`/`CONFIG.md`, and in the operator skill if operators use it. `atr usage --plan` is the vendor plan meter (`src/plan_usage.rs`).
- **Doctor / status:** new health facts get a `doctor` line (ok/warn/fail) and, if useful, a `status` line and dashboard badge.
- **Prompt text:** per-task additions go after `prompt::VARIABLE_MARKER` via `task::insert_before_messages`, never into the stable prefix (`tests/lessons.rs` asserts the prefix hash stays equal when lessons change).
- **Dashboard:** keep it **read-only** (GET `dashboard.json` + `dashboard.html`, and on a hub GET `hub.json` + `hub_dashboard.html`; no mutating endpoints, no actions). The hub page's main view is plain words: no task keys, raw states, labels or column names outside a **Details** block, times as `HH:MM UTC (HH:MM <city>)`, every wording change covered in `src/hub/dash/tests.rs`. A worker (`--role worker`) serves only its own small page at `/` (#242, `src/worker_page.rs`: pure `build` over this process's `/status` and the `hub_report::Link`, `render` to HTML with no script and no JSON route; wording tests in `src/worker_page/tests.rs`). It answers local requests only (`dashboard::is_local`: loopback peer from `http::serve_app`'s connect info, loopback `Host`, no proxy header), shows no queue, usage or logs, and `/machine` + `/dashboard.json` stay 404 there unless `[dashboard] worker_page = true`. Do not add routes a hub would need beyond `/status`. Never expose secret values — env var names only. `plan_usage` may GET only the URLs in `ALLOWED_GET_URLS` (`src/plan_usage.rs`); a test rejects every other URL. Do not log, return, or store session tokens.
- **Docs to update with behaviour changes:** `docs/CONFIG.md`, `docs/HOW-IT-WORKS.md`, `docs/TROUBLESHOOTING.md` (plus USAGE/README as relevant).
- **Operator skill:** edit `skills/atr/SKILL.md` and copy it to `plugins/atr-operator/skills/atr/SKILL.md` — the two must be identical (`tests/skills-sync.sh` enforces this).
- No hardcoded policy: provider order, models, driver, repos all come from config.
- **TUI surface (host only):** `/provider` `/model` `/effort` `/context` `/repo` never become chat. Bare `/context` always opens the shared size catalog; apply is claude `--autocompact` / cursor model brackets only (grok/codex honesty note — no invented argv). Empty `/effort` opens the list only when that kind has real effort flags. Busy Enter is FIFO (park locally; host slashes still run; oldest parked line sends after idle). `/repo` binds spawn cwd or answer-only. Keep USAGE / HOW-IT-WORKS / TROUBLESHOOTING / operator skill honest on picker vs apply.

## PR flow

1. Branch from `main` (`git checkout -b <topic>`); small focused PRs.
2. Run fmt/clippy/tests locally; open a PR to `main`.
3. Merge only when CI is green (squash). Re-run a job only for the known flaky test.
4. Never force-push, never rewrite pushed history, never delete `main`, `develop`, `rimas-develop` or release tags.

## Release rule

- Release **only when Rimas asks**.
- Only after the post-merge `ci` run on `main` HEAD has finished **green** (wait for it; do not release while it is running).
- Then: `gh workflow run release.yml -R rimusz/agent-task-runner --ref main -f bump=patch`, wait for success, confirm the `vX.Y.Z` release.
- Docs-only changes do not need a release. A merge to `main` never releases by itself. Details: `docs/RELEASING.md`.
