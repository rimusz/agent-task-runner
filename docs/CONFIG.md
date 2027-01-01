# Configuration

All policy lives in `~/.config/atr/config.toml`. Override the path with
`--config` or `ATR_CONFIG`. Unknown keys are ignored with an info log line,
and `atr doctor` warns about them (`config keys`, with the nearest valid name),
so a config written for a newer atr still loads after a rollback. Keys that look
like secrets (`api_key`, `token`, `password`, …) are still refused, and
`atr config set` refuses to add a key it does not know. `atr serve` refuses to
start if a required setting is empty. `repo_path` (or `[[repo]]`) is required
only when GitHub intake is on.

Shipped example: [`config/example.toml`](../config/example.toml). It also
holds commented examples of every hub key: the ones that go in `hub.toml`
(`[hub]`, `[[worker]]`, `[hub.allowed_workers]`, `[hub.cost.*]`,
`[hub.router]`, `[shared_config] serve`) and the ones that go in a worker's
config (`[hub_report]`, `[shared_config] hub_url`, `[dashboard] worker_page`).
`atr init` writes this file (or merges missing keys). Reload a running daemon
with SIGHUP (`atr providers` edits do that) or `atr service restart`.

### Key index

Every key in [`config/example.toml`](../config/example.toml), one line. A key that
the example only mentions in prose is under "Also documented here". The link is
the section that explains it. `atr doctor` warns on a key the schema ignores
(`config keys`, with the nearest valid name).

<!-- schema:key-index:start (generated from src/config/schema.rs) -->
**Top level** — [Top level](#useful-keys)

- `listen` — [Top level](#useful-keys)
- `state_db` — [Top level](#useful-keys)
- `worktree_root` — [Top level](#useful-keys)
- `repo_path` — [Top level](#useful-keys)
- `repo_default_branch` — [Top level](#useful-keys)
- `worktree_branch_prefix` — [Top level](#useful-keys)
- `system_prompt_file` — [Top level](#useful-keys)
- `cache_hit_warn_threshold` — [Top level](#useful-keys)
- `shell_command_timeout` — [Top level](#useful-keys)
- `task_timeout` — [Top level](#useful-keys)
- `kill_grace` — [Top level](#useful-keys)
- `dry_run` — [Top level](#useful-keys)
- `task_key_prefix` — [Top level](#useful-keys)
- `max_prompt_bytes` — [Top level](#useful-keys)
- `display_timezone` — [Top level](#useful-keys)
- `driver` — [Top level](#choosing-the-driver-provider-and-model)
- `overflow_on_cap` — [Top level](#run-wall-clock-cap)

**[ui]** — [[ui]](#display-timezone)

- `[ui] timezone` — [[ui]](#display-timezone)

**[planner]** — [[planner]](#choosing-the-driver-provider-and-model)

- `[planner] mode` — [[planner]](#choosing-the-driver-provider-and-model)
- `[planner] auto_chars` — [[planner]](#choosing-the-driver-provider-and-model)
- `[planner] max_turns` — [[planner]](#choosing-the-driver-provider-and-model)
- `[planner] max_subtasks` — [[planner]](#choosing-the-driver-provider-and-model)

**[review]** — [[review]](#choosing-the-driver-provider-and-model)

- `[review] enabled` — [[review]](#choosing-the-driver-provider-and-model)
- `[review] max_rounds` — [[review]](#choosing-the-driver-provider-and-model)
- `[review] max_turns` — [[review]](#choosing-the-driver-provider-and-model)

**[plugin]** — [[plugin]](HOW-IT-WORKS.md)

- `[plugin] test_command` — [[plugin]](HOW-IT-WORKS.md)

**[mcp]** — [[mcp]](#mcp)

- `[mcp] enabled` — [[mcp]](#mcp)
- `[mcp] token_env` — [[mcp]](#mcp)
- `[mcp] token_file` — [[mcp]](#mcp)

**[cache]** — [[cache]](#cache)

- `[cache] worktree_pool` — [[cache]](#cache)
- `[cache] headline_min_input` — [[cache]](#cache)
- `[cache] slot_ignore_untracked` — [[cache]](#cache)

**[worktree]** — [[worktree]](#held-worktree-slots-worktree)

- `[worktree] held_slot_release_after` — [[worktree]](#held-worktree-slots-worktree)
- `[worktree] held_slot_idle_release` — [[worktree]](#held-worktree-slots-worktree)

**[update]** — [[update]](INSTALL.md)

- `[update] github_repo` — [[update]](INSTALL.md)

**[tui]** — [[tui]](#useful-keys)

- `[tui] providers` — [[tui]](#useful-keys)
- `[tui] theme` — [[tui]](#useful-keys)

**[handoff]** — [[handoff]](DESIGN.md)

- `[handoff] max_bytes` — [[handoff]](DESIGN.md)
- `[handoff] include_diff` — [[handoff]](DESIGN.md)

**[github]** — [[github]](#repos)

- `[github] enabled` — [[github]](#repos)
- `[github] cli` — [[github]](#repos)
- `[github] repo` — [[github]](#repos)
- `[github] label` — [[github]](#repos)
- `[github] poll_interval` — [[github]](#repos)

**[[repo]]** — [[[repo]]](#repos)

- `[[repo]] name` — [[[repo]]](#repos)
- `[[repo]] path` — [[[repo]]](#repos)
- `[[repo]] github` — [[[repo]]](#repos)
- `[[repo]] label` — [[[repo]]](#repos)
- `[[repo]] enabled` — [[[repo]]](#repos)
- `[[repo]] branch_prefix` — [[[repo]]](#repos)
- `[[repo]] base` — [[[repo]]](#repos)
- `[[repo]] system_prompt_file` — [[[repo]]](#repos)
- `[[repo]] max_parallel` — [[[repo]]](#repos)

**[[source]]** — [[[source]]](#inbox-folder)

- `[[source]] kind` — [[[source]]](#inbox-folder)
- `[[source]] enabled` — [[[source]]](#inbox-folder)
- `[[source]] dir` — [[[source]]](#inbox-folder)
- `[[source]] poll_interval` — [[[source]]](#inbox-folder)

**[shadow]** — [[shadow]](#sources)

- `[shadow] enabled` — [[shadow]](#sources)
- `[shadow] repo` — [[shadow]](#sources)
- `[shadow] labels` — [[shadow]](#sources)
- `[shadow] poll_interval` — [[shadow]](#sources)
- `[shadow] max_parallel` — [[shadow]](#sources)
- `[shadow] key_prefix` — [[shadow]](#sources)
- `[shadow] repo_path` — [[shadow]](#sources)
- `[shadow] gh_token_env` — [[shadow]](#sources)
- `[shadow] verify_mode` — [[shadow]](#sources)

**[verify]** — [[verify]](#verify-retries)

- `[verify] enabled` — [[verify]](#verify-retries)
- `[verify] only_listed_repos` — [[verify]](#verify-retries)
- `[verify] timeout` — [[verify]](#verify-retries)
- `[verify] max_retries` — [[verify]](#verify-retries)
- `[verify] no_shell_extra_retries` — [[verify]](#verify-retries)
- `[verify] commands` — [[verify]](#verify-retries)
- `[verify] protect_tests` — [[verify]](#verify-retries)
- `[verify] protect_tests_skip_label` — [[verify]](#verify-retries)
- `[verify] test_globs` — [[verify]](#verify-retries)

**[[verify.repo]]** — [[[verify.repo]]](#verify-retries)

- `[[verify.repo]] path` — [[[verify.repo]]](#verify-retries)
- `[[verify.repo]] enabled` — [[[verify.repo]]](#verify-retries)
- `[[verify.repo]] commands` — [[[verify.repo]]](#verify-retries)

**[scratch]** — [[scratch]](#scratch-files)

- `[scratch] drop` — [[scratch]](#scratch-files)
- `[scratch] revert_docs` — [[scratch]](#scratch-files)
- `[scratch] scope` — [[scratch]](#scratch-files)

**[checklist]** — [[checklist]](DESIGN.md)

- `[checklist] enabled` — [[checklist]](DESIGN.md)
- `[checklist] max_bytes` — [[checklist]](DESIGN.md)

**[telegram]** — [[telegram]](#telegram)

- `[telegram] enabled` — [[telegram]](#telegram)
- `[telegram] bot_token_env` — [[telegram]](#telegram)
- `[telegram] allowed_chat_ids` — [[telegram]](#telegram)
- `[telegram] allowed_user_ids` — [[telegram]](#telegram)
- `[telegram] events` — [[telegram]](#telegram)
- `[telegram] token_file` — [[telegram]](#telegram)
- `[telegram] chat_id_file` — [[telegram]](#telegram)
- `[telegram] prefix` — [[telegram]](#telegram)
- `[telegram] notify_interval` — [[telegram]](#telegram)
- `[telegram] alerts` — [[telegram]](#telegram)
- `[telegram] daily_summary` — [[telegram]](#telegram)
- `[telegram] host_dir` — [[telegram]](#telegram)
- `[telegram] report_back` — [[telegram]](#telegram)
- `[telegram] model_commands` — [[telegram]](#telegram)

**[telegram.deny]** — [[telegram.deny]](#telegram)

- `[telegram.deny] rules` — [[telegram.deny]](#telegram)
- `[telegram.deny] wrapper` — [[telegram.deny]](#telegram)

**[notify.tincan]** — [[notify.tincan]](#tincan-task-pings-notifytincan)

- `[notify.tincan] enabled` — [[notify.tincan]](#tincan-task-pings-notifytincan)
- `[notify.tincan] bin` — [[notify.tincan]](#tincan-task-pings-notifytincan)
- `[notify.tincan] default_agent` — [[notify.tincan]](#tincan-task-pings-notifytincan)
- `[notify.tincan] events` — [[notify.tincan]](#tincan-task-pings-notifytincan)
- `[notify.tincan] timeout` — [[notify.tincan]](#tincan-task-pings-notifytincan)
- `[notify.tincan] urgent` — [[notify.tincan]](#tincan-task-pings-notifytincan)

**[telegram.assistant]** — [[telegram.assistant]](#telegram)

- `[telegram.assistant] enabled` — [[telegram.assistant]](#telegram)
- `[telegram.assistant] provider` — [[telegram.assistant]](#telegram)
- `[telegram.assistant] timeout` — [[telegram.assistant]](#telegram)
- `[telegram.assistant] session_max_idle` — [[telegram.assistant]](#telegram)

**[telegram.watch]** — [[telegram.watch]](#telegram)

- `[telegram.watch] enabled` — [[telegram.watch]](#telegram)
- `[telegram.watch] stuck_after` — [[telegram.watch]](#telegram)
- `[telegram.watch] quiet_hours` — [[telegram.watch]](#telegram)
- `[telegram.watch] auto_actions` — [[telegram.watch]](#telegram)
- `[telegram.watch] pr_check_interval` — [[telegram.watch]](#telegram)
- `[telegram.watch] max_turns_per_day` — [[telegram.watch]](#telegram)

**[dashboard]** — [[dashboard]](#dashboard)

- `[dashboard] enabled` — [[dashboard]](#dashboard)
- `[dashboard] bind` — [[dashboard]](#dashboard)
- `[dashboard] public_url` — [[dashboard]](#dashboard)
- `[dashboard] worker_page` — [[dashboard]](#dashboard)

**[hub]** — [[hub]](#hub-mode-hub-and-worker)

- `[hub] enabled` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] intake_labels` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] coding_labels` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] research_labels` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] review_labels` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] proof_labels` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] proof_class_label` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] coding_class_label` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] research_class_label` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] review_class_label` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] repos` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] poll_interval` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] status_poll_interval` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] retry_once` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] notify_agent` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] review_status_prefix` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] listen_agent` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] audit_comment` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] ack_timeout` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] cycle_max_age` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] placement` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] placement_max_load` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] upgrade_hold` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] command_token_file` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] assistant_worker` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] assistant_hosts` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] assistant_move_after` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] pr_watch` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] pr_watch_interval` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] pr_watch_quiet_after` — [[hub]](#hub-mode-hub-and-worker)
- `[hub] pr_watch_max_tries` — [[hub]](#hub-mode-hub-and-worker)

**[[worker]]** — [[[worker]]](#hub-mode-hub-and-worker)

- `[[worker]] name` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] label` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] status_url` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] local` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] capabilities` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] preferred_capabilities` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] proof` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] daytime_only` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] window` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] timezone` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] weekends` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] aliases` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] runner_lock` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] enabled` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] drain` — [[[worker]]](#hub-mode-hub-and-worker)
- `[[worker]] hold` — [[[worker]]](#hub-mode-hub-and-worker)

**[hub.allowed_workers]** — [[hub.allowed_workers]](#hub-mode-hub-and-worker)

- `[hub.allowed_workers] "owner/<repo>"` — [[hub.allowed_workers]](#hub-mode-hub-and-worker)
- `[hub.allowed_workers] coding` — [[hub.allowed_workers]](#hub-mode-hub-and-worker)

**[hub.author_agents]** — [[hub.author_agents]](#hub-mode-hub-and-worker)

- `[hub.author_agents] "<login>"` — [[hub.author_agents]](#hub-mode-hub-and-worker)

**[hub.cost.coding]** — [[hub.cost.coding]](#hub-mode-hub-and-worker)

- `[hub.cost.coding] cores` — [[hub.cost.coding]](#hub-mode-hub-and-worker)
- `[hub.cost.coding] memory_mb` — [[hub.cost.coding]](#hub-mode-hub-and-worker)

**[hub.cost.proof]** — [[hub.cost.proof]](#hub-mode-hub-and-worker)

- `[hub.cost.proof] cores` — [[hub.cost.proof]](#hub-mode-hub-and-worker)
- `[hub.cost.proof] memory_mb` — [[hub.cost.proof]](#hub-mode-hub-and-worker)

**[hub.cost.research]** — [[hub.cost.research]](#hub-mode-hub-and-worker)

- `[hub.cost.research] cores` — [[hub.cost.research]](#hub-mode-hub-and-worker)
- `[hub.cost.research] memory_mb` — [[hub.cost.research]](#hub-mode-hub-and-worker)

**[hub.router]** — [[hub.router]](#hub-mode-hub-and-worker)

- `[hub.router] enabled` — [[hub.router]](#hub-mode-hub-and-worker)
- `[hub.router] spark_provider` — [[hub.router]](#hub-mode-hub-and-worker)
- `[hub.router] quota_threshold` — [[hub.router]](#hub-mode-hub-and-worker)
- `[hub.router] easy_labels` — [[hub.router]](#hub-mode-hub-and-worker)
- `[hub.router] normal_labels` — [[hub.router]](#hub-mode-hub-and-worker)
- `[hub.router] hard_labels` — [[hub.router]](#hub-mode-hub-and-worker)

**[hub.router.tiers]** — [[hub.router.tiers]](#hub-mode-hub-and-worker)

- `[hub.router.tiers] easy` — [[hub.router.tiers]](#hub-mode-hub-and-worker)
- `[hub.router.tiers] normal` — [[hub.router.tiers]](#hub-mode-hub-and-worker)
- `[hub.router.tiers] hard` — [[hub.router.tiers]](#hub-mode-hub-and-worker)

**[shared_config]** — [[shared_config]](#shared-config-shared_config)

- `[shared_config] serve` — [[shared_config]](#shared-config-shared_config)
- `[shared_config] hub_url` — [[shared_config]](#shared-config-shared_config)
- `[shared_config] worker` — [[shared_config]](#shared-config-shared_config)
- `[shared_config] poll_interval` — [[shared_config]](#shared-config-shared_config)

**[hub_report]** — [[hub_report]](#hub-mode-hub-and-worker)

- `[hub_report] hub_url` — [[hub_report]](#hub-mode-hub-and-worker)
- `[hub_report] worker` — [[hub_report]](#hub-mode-hub-and-worker)
- `[hub_report] heartbeat_interval` — [[hub_report]](#hub-mode-hub-and-worker)
- `[hub_report] command_token_file` — [[hub_report]](#hub-mode-hub-and-worker)
- `[hub_report] trust_plain_http` — [[hub_report]](#hub-mode-hub-and-worker)

**[prompt_alert]** — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)

- `[prompt_alert] enabled` — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)
- `[prompt_alert] interval` — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)
- `[prompt_alert] login_check` — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)
- `[prompt_alert] login_interval` — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)
- `[prompt_alert] login_warn_before` — [[prompt_alert]](#worker-human-prompt-and-cli-login-health-checks-prompt_alert)

**[upgrade]** — [[upgrade]](#follow-the-hubs-version-upgrade-follow_hub)

- `[upgrade] follow_hub` — [[upgrade]](#follow-the-hubs-version-upgrade-follow_hub)

**[log]** — [[log]](#service-stderr-file)

- `[log] path` — [[log]](#service-stderr-file)
- `[log] max_bytes` — [[log]](#service-stderr-file)
- `[log] keep` — [[log]](#service-stderr-file)

**[retry]** — [[retry]](#transient-retries)

- `[retry] enabled` — [[retry]](#transient-retries)
- `[retry] max_attempts` — [[retry]](#transient-retries)
- `[retry] backoff` — [[retry]](#transient-retries)

**[restart]** — [[restart]](#serve-restart-recovery)

- `[restart] resume` — [[restart]](#serve-restart-recovery)

**[selfheal]** — [[selfheal]](#self-heal)

- `[selfheal] enabled` — [[selfheal]](#self-heal)
- `[selfheal] reap` — [[selfheal]](#self-heal)
- `[selfheal] settle` — [[selfheal]](#self-heal)
- `[selfheal] cleanup` — [[selfheal]](#self-heal)
- `[selfheal] check` — [[selfheal]](#self-heal)
- `[selfheal] interval` — [[selfheal]](#self-heal)
- `[selfheal] check_interval` — [[selfheal]](#self-heal)
- `[selfheal] stuck_timeout` — [[selfheal]](#self-heal)
- `[selfheal] artifact_age` — [[selfheal]](#self-heal)
- `[selfheal] slot_grace` — [[selfheal]](#self-heal)
- `[selfheal] disk_min_mb` — [[selfheal]](#self-heal)
- `[selfheal] health_dir` — [[selfheal]](#self-heal)
- `[selfheal] lock_files` — [[selfheal]](#self-heal)
- `[selfheal] prune_dirs` — [[selfheal]](#self-heal)
- `[selfheal] summary_names` — [[selfheal]](#self-heal)

**[labels.<name>]** — [[labels.<name>]](#run-wall-clock-cap)

- `[labels.<name>] run_timeout` — [[labels.<name>]](#run-wall-clock-cap)
- `[labels.<name>] stall_resumes` — [[labels.<name>]](#run-wall-clock-cap)
- `[labels.<name>] notify_agent` — [[labels.<name>]](#run-wall-clock-cap)

**[host]** — [[host]](#host-resource-gate)

- `[host] enabled` — [[host]](#host-resource-gate)
- `[host] max_load` — [[host]](#host-resource-gate)
- `[host] min_memory_mb` — [[host]](#host-resource-gate)
- `[host] settle` — [[host]](#host-resource-gate)
- `[host] max_total` — [[host]](#host-resource-gate)
- `[host] max_testing` — [[host]](#host-resource-gate)
- `[host] max_coding` — [[host]](#host-resource-gate)
- `[host] max_research` — [[host]](#host-resource-gate)
- `[host] max_heavy` — [[host]](#host-resource-gate)
- `[host] adaptive` — [[host]](#host-resource-gate)
- `[host] max_total_adaptive` — [[host]](#host-resource-gate)
- `[host] adaptive_max_load` — [[host]](#host-resource-gate)
- `[host] adaptive_min_available_pct` — [[host]](#host-resource-gate)

**[gc]** — [[gc]](#cleanup-gc)

- `[gc] daily` — [[gc]](#cleanup-gc)
- `[gc] on_task_end` — [[gc]](#cleanup-gc)
- `[gc] worktree_retention` — [[gc]](#cleanup-gc)
- `[gc] shadow_min_age` — [[gc]](#cleanup-gc)
- `[gc] pool_idle_days` — [[gc]](#cleanup-gc)
- `[gc] pool_clean` — [[gc]](#cleanup-gc)
- `[gc] pool_git_gc` — [[gc]](#cleanup-gc)
- `[gc] min_free_gb` — [[gc]](#cleanup-gc)
- `[gc] warn_size_gb` — [[gc]](#cleanup-gc)
- `[gc] event_retention` — [[gc]](#cleanup-gc)
- `[gc] run_retention` — [[gc]](#cleanup-gc)
- `[gc] session_files` — [[gc]](#cleanup-gc)

**[[provider]]** — [[[provider]]](#provider-capabilities)

- `[[provider]] name` — [[[provider]]](#provider-capabilities)
- `[[provider]] kind` — [[[provider]]](#provider-capabilities)
- `[[provider]] enabled` — [[[provider]]](#provider-capabilities)
- `[[provider]] cache_window` — [[[provider]]](#provider-capabilities)
- `[[provider]] system_prompt_flag` — [[[provider]]](#provider-capabilities)
- `[[provider]] keep_alive` — [[[provider]]](#provider-capabilities)
- `[[provider]] keepwarm` — [[[provider]]](#provider-capabilities)
- `[[provider]] keepwarm_max_pings` — [[[provider]]](#provider-capabilities)
- `[[provider]] plugin` — [[[provider]]](#provider-capabilities)
- `[[provider]] config_overrides` — [[[provider]]](#provider-capabilities)
- `[[provider]] fallback_models` — [[[provider]]](#provider-capabilities)
- `[[provider]] preset` — [[[provider]]](#provider-capabilities)
- `[[provider]] model` — [[[provider]]](#provider-capabilities)

**[[provider.quota]]** — [[[provider.quota]]](#plan-usage-read-only)

- `[[provider.quota]] window` — [[[provider.quota]]](#plan-usage-read-only)
- `[[provider.quota]] budget` — [[[provider.quota]]](#plan-usage-read-only)
- `[[provider.quota]] unit` — [[[provider.quota]]](#plan-usage-read-only)
- `[[provider.quota]] threshold` — [[[provider.quota]]](#plan-usage-read-only)

**[proof]** — [[proof]](#loop-count-by-cost-proof-loop_count_)

- `[proof] app_repos` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] standing_approval` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] scope_file` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] simulator_idle_shutdown_minutes` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] emulator_idle_shutdown_minutes` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] loop_count_fast` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] loop_count_slow` — [[proof]](#loop-count-by-cost-proof-loop_count_)
- `[proof] loop_minutes_threshold` — [[proof]](#loop-count-by-cost-proof-loop_count_)

**[proof.repo.<name>]** — [[proof.repo.<name>]](#per-app-repo-proofreponame)

- `[proof.repo.<name>] config_only_globs` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] config_only_loop_flows` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] carry_over` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] preflight` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] env_file` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] ios_bundle_id` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] android_package` — [[proof.repo.<name>]](#per-app-repo-proofreponame)
- `[proof.repo.<name>] e2e_dir` — [[proof.repo.<name>]](#per-app-repo-proofreponame)

**Also documented here** (in the section, not as an assignment in the example file)
- `[labels.<name>] max_tokens` — [[labels.<name>]](#per-task-kill-switch)
- `[labels.<name>] max_cost_usd` — [[labels.<name>]](#per-task-kill-switch)
- `[labels.<name>] max_turns_total` — [[labels.<name>]](#per-task-kill-switch)
- `[labels.<name>] max_repeated_failures` — [[labels.<name>]](#per-task-kill-switch)
- `[[provider]] max_tokens` — [[[provider]]](#per-task-kill-switch)
- `[[provider]] max_cost_usd` — [[[provider]]](#per-task-kill-switch)
- `[[provider]] max_turns_total` — [[[provider]]](#per-task-kill-switch)
- `[[provider]] max_repeated_failures` — [[[provider]]](#per-task-kill-switch)
- `[telegram.assistant] providers` — [[telegram.assistant]](#telegram)
- `[telegram.agent] enabled` — [[telegram.agent]](#telegram)
- `[telegram.agent] owner` — [[telegram.agent]](#telegram)
- `[telegram] bot` — [[telegram]](#assistant-roster)
- `[[telegram.bot]] name` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] persona_file` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] memory_dir` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] telegram_chats` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] slack_channels` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] token_env` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] token_file` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] provider` — [[[telegram.bot]]](#assistant-roster)
- `[[telegram.bot]] escalation` — [[[telegram.bot]]](#escalation-rules)
- `[[telegram.bot]] daily_turns` — [[[telegram.bot]]](#per-bot-daily-budgets)
- `[[telegram.bot]] daily_tokens` — [[[telegram.bot]]](#per-bot-daily-budgets)
- `[[telegram.bot]] daily_tasks` — [[[telegram.bot]]](#per-bot-daily-budgets)
- `[telegram.bot_messages] enabled` — [[telegram.bot_messages]](#messages-between-bots)
- `[telegram.bot_messages] max_hops` — [[telegram.bot_messages]](#messages-between-bots)
- `[telegram.bot_messages] max_messages` — [[telegram.bot_messages]](#messages-between-bots)
- `[telegram.items] enabled` — [[telegram.items]](#telegram)
- `[telegram.automations] enabled` — [[telegram.automations]](#telegram)
- `[telegram.automations] pr_check_interval` — [[telegram.automations]](#telegram)
- `[telegram.suggestions] enabled` — [[telegram.suggestions]](#telegram)
- `[telegram.suggestions] every` — [[telegram.suggestions]](#telegram)
- `[telegram.suggestions] focus` — [[telegram.suggestions]](#telegram)
- `[telegram.suggestions] max_turns_per_day` — [[telegram.suggestions]](#telegram)
- `[telegram.skills] enabled` — [[telegram.skills]](#telegram)
- `[slack] enabled` — [[slack]](#slack-slack)
- `[slack] word_commands` — [[slack]](#slack-slack)
- `[slack] mention_channels` — [[slack]](#slack-slack)
- `[lessons] enabled` — [[lessons]](#lessons)
- `[lessons] provider` — [[lessons]](#lessons)
- `[lessons] ttl` — [[lessons]](#lessons)
- `[selfcheck] enabled` — [[selfcheck]](#self-check-selfcheck)
- `[swarm_awareness] enabled` — [[swarm_awareness]](#swarm-awareness)
- `[verify] pass_env` — [Verify environment](#verify-environment)
- `[[repo]] pr_watch` — [[[repo]]](#repos)
- `[[provider]] keepwarm_min_tokens` — [[[provider]]](#provider-capabilities)
<!-- schema:key-index:end -->


### Upgrading: app-specific values are config keys

Values that older releases had built in are config keys now, with neutral
defaults. If you relied on the built-in proof scope repo, notify agent, review
status prefix or protected branch, set these before you upgrade:

| Key | Default now | What it does |
|---|---|---|
| `[proof] app_repos` | `[]` (none) | repos whose proof lanes get the Dev Client loop-flow scope and the standing approval note |
| `[proof] standing_approval` | `""` | text added to the pre-authorized block of a proof lane on such a repo |
| `[proof] scope_file` | `""` (built-in example) | proof scope map for a repo without its own `.atr/proof-scope.toml` / `qa/e2e/proof-scope.toml` |
| `[hub] notify_agent` | `""` (no end-wake) | the agent that gets the hub's end-wake |
| `[hub] review_status_prefix` | `"atr"` | review lane statuses `<prefix>/review-cli`, `<prefix>/review-agy` |
| `[telegram.deny] protected_branches` | `[]` | branches besides `main` and `develop` that `git branch -D` refuses |

`atr doctor` warns when proof lanes are set up without `[proof] app_repos`,
when `[proof] scope_file` is missing, and when a hub has no notify agent.

### Service stderr file

On macOS the LaunchAgent sends the service's stderr to
`~/Library/Logs/atr.boot.err` (`atr.hub.boot.err` for the hub service). The
file holds what atr prints before its log starts, for example why it could
not start, and after that a copy of each line it logs. launchd never rotates
it, so atr keeps it small itself:

- Over 1 MiB, `atr serve` copies the last 1 MiB to `atr.boot.err.1`
  (replacing the one before) and starts the file again, with one line at the
  top that says so. It checks first thing at start, before the config is
  read, and then once a minute. So the two files together stay near 2 MiB.
- The launcher (`~/.config/atr/atr-serve.sh`) does the same before it starts
  atr, for the file the plist names in `ATR_BOOT_LOG`. That covers a service
  that cannot start atr at all.
- `atr doctor` prints a `boot log` line per installed LaunchAgent with the
  file's size (`boot log (hub)` for the hub's), and warns when it is over
  2 MiB: the running atr is from before this limit, or the service is
  stopped. `atr service restart` fixes the first.

Nothing is set in the config for this. A LaunchAgent written by an older atr
has no `ATR_BOOT_LOG`; the running `atr serve` still trims its own stderr
file, and `atr service install` rewrites the plist and the launcher. On Linux
the systemd unit sends stderr to the journal, which rotates itself: nothing
is trimmed there. `[log] path` is separate and has its own rotation
(`max_bytes`, `keep`).

### Service stop and restart times (macOS)

Both LaunchAgents (`dev.atr.serve` and `dev.atr.hub`) carry two launchd keys.
`atr service install` writes them; nothing is set in the config for this.

| Key | Value | What it does |
|---|---|---|
| `ExitTimeOut` | `60` | The seconds launchd waits after the SIGTERM of a stop (`atr service restart`, `atr upgrade`, a logout, a shutdown) before it sends SIGKILL. On SIGTERM `atr serve` stops the agent CLIs of its running tasks, releases the runner lock and exits; a SIGKILL in the middle of that can leave agent processes and the lock behind for the next start to clean up. Without the key launchd waits 5 seconds. 60 is the most launchd applies: a plist with a larger number gets 60. |
| `ThrottleInterval` | `10` | The least seconds between two starts. `KeepAlive` makes launchd start atr again whenever it exits, so a service that cannot start (a config that does not load, a state db of a newer schema) is tried once every 10 seconds and no faster. 10 is also launchd's documented default; the plist states it so the pace does not depend on that default. |

A plist written by an older atr has neither key. `atr doctor` prints a
`launchd keys` line per installed LaunchAgent (`launchd keys (hub)` for the
hub's) with the two values, and warns when a key is missing. atr never
rewrites an installed plist by itself: run `atr service install` again. It
writes both plists, keeps the old file as `<plist>.bak` and reloads the
services, the worker only when it is idle. A value you set by hand is shown as
it is, and the next `atr service install` writes atr's values over it. For an
`ExitTimeOut` over 60 the line adds `(launchd applies 60s at most)`; that is
not a warning.

### Android SDK (`ANDROID_HOME`)

A host has the `android` capability when atr finds `adb`. Nothing is set in
the config for this. atr looks, in this order:

1. in every folder of its `PATH`;
2. under `platform-tools` of the SDK that `ANDROID_HOME` names, then the one
   `ANDROID_SDK_ROOT` names;
3. with neither variable set: under `platform-tools` of the SDK at its
   default place, `~/Library/Android/sdk` on macOS and `~/Android/Sdk` on
   Linux (where Android Studio installs it).

A variable that is set is taken at its word: the default place is then not
looked at, also when the folder it names has no `adb`.

launchd and systemd start a service without the variables of a login shell,
so `ANDROID_HOME` from `~/.zshrc` never reaches `atr serve`. Up to 0.1.77 a
worker on a Mac with the SDK at the default place and `adb` not on the
service's `PATH` reported `android: false`, and a hub gave it no Android
lane. Step 3 covers that host with no setting.

`atr service install` and `atr service upgrade` also write `ANDROID_HOME`
into the service files (the LaunchAgent's `EnvironmentVariables`, a unit's
`Environment=`) when the SDK is at the default place, so the agent CLIs atr
starts and the build tools under them find it too. A host without that
folder gets no key. An `ANDROID_HOME` you put into a service file by hand,
for an SDK somewhere else, is kept whenever atr writes the file again. A
service file written by an older atr gets the key from `atr service upgrade`
(it reloads the services, the worker only when it is idle). `shadow.env` works
as well: the launcher reads it before it starts atr.

`atr doctor` prints an `android` line: `adb at <path> (<where from>)`, or
`no adb on PATH or in <folders it looked in>`. That is a warning only on a
host that watches an Android lane label (`atr:<name>:android` in a
`[[repo]] label`). Doctor runs in your terminal, with your shell's variables;
when the installed worker service would get another answer with its own
`PATH` and variables, a second line `android (service)` says so: a warning
when your terminal finds `adb` and the service would not (the worker reports
`android: false`), `ok` when only the service finds it.

The 60 second limit and the 5 seconds without the key were measured on macOS
27.2.1 (2026-12-04) with a process that ignores SIGTERM: plists with 90 and
with 120 both showed `exit timeout = 60` in `launchctl print` and were killed
after 60 seconds, one with 30 after 30. Other macOS versions were not
measured. `atr serve` itself needs far less: a worker with a running task
stopped in 0.1 seconds in the same run, and everything a stopping atr does has
to fit in these 60 seconds.

A task that was running when the worker stopped is queued again at the next
start ([TROUBLESHOOTING.md](TROUBLESHOOTING.md), `interrupted by atr restart;
resuming`). On Linux the systemd units are unchanged: systemd's own stop
timeout is 90 seconds by default.

## Plan usage (read-only)

`atr usage --plan`, MCP `plan_usage`, and the dashboard usage cell read vendor plan meters. So does a `GET /status`: when the five-minute cache is stale it starts one refresh in the background and answers at once with what it has, so a worker with no page open still reports its meters to the hub (the hub's router and the hub dashboard's usage bars read them from `/status`). `ATR_PLAN_USAGE=off` in the service environment turns every read off. There is no config key. GETs are an allow-list in `src/plan_usage.rs`. The only POST is Cursor token refresh, `https://api2.cursor.sh/oauth/token`.

| Provider | Source |
|---|---|
| claude | `GET https://api.anthropic.com/api/oauth/usage` using `~/.claude/.credentials.json` (not stored). If that file is missing, the last `claude_stream` window already in atr's database is shown only while its `resets_at` is still in the future. A stored window whose `resets_at` has passed is `unknown` with source `stored claude_stream (stale)`. The old utilization is not rolled forward. The dashboard usage cell merges stored windows and current plan meters into one line (`5h 1% · 7d 4% · resets Nov 28`). A passed stored window is not a meter. |
| cursor | `GET https://cursor.com/api/usage-summary`. The session cookie is `WorkosCursorSessionToken=<user id>::<access token>`. The user id comes from the JWT `sub`, from `cursorAuth/userId`, or (when those are absent) from `cursorAuth/stripeMembershipAuthId`, `cursorAuth/cachedScopedProfile` `authId`, `glass.lastSignedInAuthId`, or `~/.cursor/cli-config.json` `authInfo.authId` (the `user_…` segment). The access token is `cursorAuth/accessToken` in `state.vscdb`. When that value is not a session JWT (Cursor sets `cursor.storage.authTokenEncryptionAtRest`), or the JWT `exp` has passed, or the usage call returns HTTP 401, atr reads the macOS login-keychain item `cursor-refresh-token` (account `cursor-user`) and POSTs `{"grant_type":"refresh_token","client_id":"cli","refresh_token":...}` to `https://api2.cursor.sh/oauth/token`, the same call `cursor-agent` makes. A `session_rt_` refresh token also sends a DPoP proof signed by the `cursor-dpop-key` item. The new access token is written back with `security -i` (`add-generic-password -U` on `cursor-access-token`). If that write fails, the token stays in the serve process only. Nothing is logged. If the keychain is not readable, the row is `unknown`. |
| codex | `GET https://chatgpt.com/backend-api/wham/usage` using `~/.codex/auth.json` (`tokens.access_token`, `tokens.account_id`). An API-key login has no ChatGPT plan meter. The dashboard usage cell is `API key; usage not supported`. |
| grok | Local `grok agent stdio` JSON-RPC `_x.ai/billing` (the same probe as reported usage). Not an HTTP call. |
| agy | `agy usage --json` on the same five-minute cache refresh (20s, read-only, no agent turn, no login, no keychain). The binary is the provider `cli` (same resolution as a task). Parses both the structured `command.data.groups` buckets and the tab-separated `response` table (as well as plain `agy usage` text), converting remaining share to used percent (`100 - remaining`) for `gemini_5h`, `gemini_7d`, `claude_gpt_5h`, and `claude_gpt_7d`. A reset at or before 1970-01-02 is omitted (the window has not started). The dashboard, `atr status`, and Telegram/Slack `/usage` show `gemini 5h 27% · 7d 10% · resets Dec 21 · claude/gpt 5h 3% · 7d 2% · resets Dec 18`; the hub dashboard Usage box shows percent left and reset time per window. Routing and `skip_at` use these windows to fall back across agy model families or fail over to another provider before hitting a quota error. A missing binary, non-zero exit, timeout, or output that says the CLI is not logged in is `unknown` (`agy not signed in in this session`) and logged once; unparseable output is `unknown` (`unrecognized agy usage output`) and never fails a task. |
| opencode | `unknown`. No proven GET plan meter for this CLI. |
| spark, ollama | `unknown`. Local servers have no plan meter. The dashboard hides Spark usage even when the provider `kind` is `codex` and would otherwise repeat the Codex API-key line. |

One provider's failure is an `error` on that row only. Rows are cached in memory for about five minutes. `ATR_PLAN_USAGE=off` skips the reads (used by tests and locked-down hosts). `ATR_PLAN_USAGE_HOME` overrides the home directory the adapters read (tests only; do not point it at a copy of real tokens in logs).

## Where files live

| What | Path |
|---|---|
| Config | `~/.config/atr/config.toml` (+ `system-prompt.md`, `atr-serve.sh`) |
| Secrets | `~/.config/atr/shadow.env` (mode 0600). Never in the plist or config |
| State DB | `~/.local/share/atr/state.db` (an existing `~/.config/atr/state.db` is reused) |
| Logs | `[log] path` (macOS init uses `~/Library/Logs/atr/atr.log`) |
| Service stderr (macOS) | `~/Library/Logs/atr.boot.err` (worker), `atr.hub.boot.err` (hub), each with one older part beside it as `.1`. See [Service stderr file](#service-stderr-file) |
| Worktrees | `{worktree_root}/{repo}/.atr/wt/<provider>-<n>` (pool; or `{repo}/{task-key}` if `worktree_pool = false`) |
| Hub config | `~/.config/atr/hub.toml` (the hub service; written by `atr service install`) |
| Hub state DB | `~/.local/share/atr/hub/hub-state.db` (its own folder, never the worker's) |
| Upgrade backup | `~/.local/share/atr/backup/`: the binary, the configs and every state db of the host as they were before the last `atr upgrade` (`state.db`, and the hub's under `hub/`), listed in `backup.json`. `atr rollback` restores it |
| State DB copy from before a schema migration | `<state db>.schema-<n>.bak` beside each state db (`state.db.schema-8.bak` after 0.1.75), written by the atr that migrates it; one per db, the newest. See [hub-and-workers.md](hub-and-workers.md#upgrade-order) |
| LaunchAgents | `~/Library/LaunchAgents/dev.atr.serve.plist` (worker), `dev.atr.hub.plist` (hub) |
| systemd | `~/.config/systemd/user/atr.service` (worker), `atr-hub.service` (hub) |

```bash
atr --config ~/.config/atr/config.toml status
```

Environment (not secrets):

| Variable | Effect |
|---|---|
| `ATR_CONFIG` | Config path (same as `--config`) |

`atr config get github.label` and `atr config set github.label for:atr` (or
Telegram `/config get` / `/config set`, which Confirm first) edit the same file
with the same validation: secret keys are refused, the new file must parse,
comments are kept, a backup is written beside the file (`config.toml.bak`;
`hub.toml.bak` when the edit is on the hub's config) and the running service is
reloaded with SIGHUP. `atr config migrate` converts shorthand
`repo_path` + `[github].repo` into `[[repo]]` and leaves the old keys in place.

## Useful keys

`driver`, `[planner]`, `[review]`, `[plugin]`, `[github] enabled / repo / label`
(default `for:atr`), `[dashboard] enabled / bind`, `[telegram]` and
`[telegram.assistant]`, `[tui] providers`, `[ui] timezone`, `[[provider]]` order and `enabled`, `[mcp]`, `[cache]`,
`[retry]`, `[restart]`, `[selfheal]`, `[host]`,
`overflow_on_cap`, `liveness_paths`, `[labels.<name>]` (per-label `run_timeout` /
`stall_resumes` / `overflow_on_cap` / `liveness_paths` / `notify_agent`),
`[notify.tincan]`,
`[[source]]`, `max_prompt_bytes` (default `256k`; CLI/HTTP/MCP prompts and
inbox files).

### Display timezone

Times in `atr status`, usage, and the dashboard use one zone. Telegram `/status` and `/tasks` show the last 24 hours by default (`24 hours (UTC)` in the card; a rolling window, the same in every zone) and print times in UTC because task timestamps are stored in UTC. Other Telegram clocks still use this zone:

```toml
display_timezone = ""          # empty or "local" = host local zone
[ui]
timezone = "Asia/Dubai"        # optional IANA override; wins over display_timezone
```

`[ui] timezone` is an IANA name (`Asia/Dubai`, `UTC`, `Europe/Vilnius`) or empty/`local`. It overrides the top-level `display_timezone` when set. An invalid name still loads (falls back to the host local zone) and `atr doctor` warns (`timezone`). Set it with `atr config set ui.timezone Asia/Dubai`.

### Cache

```toml
[cache]
worktree_pool = true
headline_min_input = 40000
avoidable_miss_warn_rate = 0.25
slot_ignore_untracked = [".boost", ".boostgraph"]
```

`slot_ignore_untracked` lists untracked paths (relative to the worktree root)
that are tool caches, not task work. A finished task whose pool tree holds
nothing else does not keep its slot, and those paths are left out of the
`refs/atr/leftover/...` snapshot when the slot is reused. A tracked file under
one of them still counts once it changes. The default is `.boost` and
`.boostgraph`; `[]` turns the rule off. An entry that is absolute or contains
`..` is skipped with a warning. See
[TROUBLESHOOTING.md](TROUBLESHOOTING.md) for held slots and `atr slots`.

### Held worktree slots (`[worktree]`)

```toml
[worktree]
held_slot_release_after = "24h"
# held_slot_idle_release = "24h"   # opt-in, off by default
```

A finished task (`idle` or `needs_attention`) whose pool tree still has
undelivered work keeps its slot (#183). Once the task has rested this long,
atr releases the slot by itself, the same way `atr slots release <task>`
does: the uncommitted and unpushed work is saved under
`refs/atr/leftover/<slot>-<unix-ts>`, the slot is freed, and the task keeps
its status and history (#364). The tree's files are never touched by the
release, and the task keeps its stored tree as the directory its next turn
prefers: a follow-up takes that slot back as it is when it is still free.
Another task may take the slot meanwhile; it saves leftovers before its usual
reset, the released task then forgets that directory (its next turn is
allocated and reset the normal way), and the work stays in the leftover ref. The check runs once a minute in
`atr serve` (worker role). A running task, a queued one, a task with a live
run (an open session turn) are never released, and neither are TUI and chat (Telegram, Slack)
assistant sessions unless `held_slot_idle_release` is set (below). Default `24h`; `off` (or `0s`) never releases a slot, and then
`atr doctor` warns (`held slot age`) about a slot held longer than 24 hours.
Each release logs `auto-released held worktree slot` with the task, the slot,
the reason (`needs_attention for 1d 2h (held_slot_release_after 1d)`) and the
leftover ref. `atr status` lists every held slot with its age and when it is
released (`held slot claude-0 (app): app-repo-359 needs_attention; held 26h
3m; auto-release due now`; `/status` `held_slots`). `/status` keeps that list
and reads the pool trees again (a `git` call per parked tree) only when a task
comes to rest, starts or is released, or in the background every 15 seconds,
so a busy host still answers `/status` quickly. A slot whose work is all
delivered is never held, so it needs no timeout. Set it with
`atr config set worktree.held_slot_release_after 12h` (or `off`).

`held_slot_idle_release` (default absent = `off`) is the same release for an
idle TUI (`atr tui`, `atr ask`) or chat assistant session (Telegram `tg…` or Slack `sl_…` keys) that holds a slot
with undelivered work: once its last turn ended this long ago, the once-a-minute
check saves the work under `refs/atr/leftover/<slot>-<unix-ts>` and frees the
slot, exactly like `atr slots release <task>`; the files and the session stay.
A session with a turn running, a queued one, or one whose last turn ended
inside the window is kept. Every automatic release (tasks and sessions) logs
`auto-released held worktree slot` and sends one `held` notification:
`released idle slot claude-0 (held by cli-default, idle for 1d 1h
(held_slot_idle_release 1d)); work saved at refs/atr/leftover/claude-0-<ts>`.
It is a `held` event, so a non-empty `[telegram] events` or `[slack] events`
list that leaves out `held` does not get it; add `held` there to see releases.
`atr status` shows the policy per slot (`auto-release in 5h`) instead of
`no auto-release (session; [worktree] held_slot_idle_release is off)`.
Set it with `atr config set worktree.held_slot_idle_release 24h`.

Per provider: `cache_window` (Claude default `5m`, others `60m`),
`system_prompt_flag`, `keep_alive` (Ollama default `24h`). `avoidable_miss_warn_rate`
sets the 24 h avoidable prompt-cache miss rate above which `atr doctor` warns
(providers reporting no cache numbers show `unknown`, not a miss). See
[HOW-IT-WORKS.md](HOW-IT-WORKS.md#token-caching) and [USAGE.md](USAGE.md#prompt-cache).

`native_agents_md` (per provider) says the CLI loads the repo's `AGENTS.md`
from its working directory by itself, so atr leaves the file out of its
stable prefix and it is not sent twice (#627). Default by kind: `true` for
`codex`, `opencode` and `cursor`; `false` for the others. Claude Code reads
`CLAUDE.md`, not `AGENTS.md`: set `native_agents_md = true` on a Claude
provider when the repo's `CLAUDE.md` includes `@AGENTS.md`. Set it `false`
to keep atr's copy (for example when `AGENTS.md` is not committed, so the
worktree has none). Either way the prefix bytes stay the same from run to
run. Set it with `atr config set provider.claude.native_agents_md true`.

```toml
[[provider]]
name = "claude"
kind = "claude"
native_agents_md = true   # CLAUDE.md has @AGENTS.md
```

OpenCode attaches the stable prefix as a file, and OpenCode puts the attached
path into the message text. atr therefore writes it to one path per provider
and prefix content under the state directory
(`<state dir>/prefix/<provider>/<hash>.md`), not into the pool slot or the
task's folder, so every slot and task with the same prefix sends the same
bytes (#628). Files there unused for 7 days are removed.

**Codex instructions.** For `kind = "codex"` providers atr passes its stable
prefix (system prompt, provider contract; repo `AGENTS.md` only with
`native_agents_md = false`, since Codex loads it itself) as
`-c model_instructions_file="<worktree>/.atr/system.md"`. This **replaces**
Codex's built-in base prompt, so Codex follows atr's rules (atr owns commits,
pushes and PRs; answer format; shadow limits). Needs a codex-cli that reads
`model_instructions_file` (renamed from `experimental_instructions_file` in
early 2026; checked on codex-cli 0.166). The key is sent on the first run of a
session; Codex stores the instructions in the session, so resumed turns keep
them. To use your own file instead, set it as a provider override
(`atr providers add codex --kind codex --override
'model_instructions_file="/path/to/file.md"'`); atr then doesn't add its own.
atr v0.1.35 and earlier sent `instructions_file`, which codex-cli ignores, so
Codex ran on its own base prompt without atr's instructions.

**Codex approvals reviewer.** Every headless Codex run atr starts (new and
resumed) also gets
`-c approvals_reviewer="user"`. codex-cli 0.180 made eligible
`workspace-write` sessions default to automatic approval review (`auto_review`,
a reviewer model that judges sandbox escalation requests, which adds latency
and tokens per request). atr pins `user`, the pre-0.180 behaviour, so its
headless runs do not change when a host upgrades Codex. It is a `-c` override
rather than the 0.180 `--approvals-reviewer` flag because older CLIs know the
key but not the flag (checked on codex-cli 0.179, which validates the value).
To opt into automatic review, set it as a provider override (`atr providers
add codex --kind codex --override 'approvals_reviewer="auto_review"'`); atr
then adds no pin. atr also adds no pin when `args` or `extra_args` already
pick the reviewer (`-c`/`--config approvals_reviewer=…`,
`--approvals-reviewer`, `--approve-for-me`,
`--dangerously-bypass-approvals-and-sandbox`). Prefer the override:
`--approve-for-me` conflicts with the `-s` sandbox flag atr passes on new
runs, so Codex rejects that command line. Only these provider-level choices
count: a reviewer set in your global Codex `config.toml` or a Codex profile
is overridden by atr's `-c` pin, so atr runs behave the same on every host.
The pin covers atr's headless runs only. A native `/cli` handoff starts Codex
without it, so Codex's own default applies there.

**Codex web search on non-OpenAI endpoints.** For `kind = "codex"` providers
whose effective `base_url` (from `model_providers.<name>.base_url` or an
inline `model_providers.<name> = { base_url = "…" }` table for the active
`model_provider`, or `openai_base_url` when the built-in `openai` provider is
active, in `config_overrides` or `-c`/`--config` args) points at a
non-OpenAI host, atr defaults `-c web_search="disabled"` on headless runs
(new and resumed), because OpenAI-compatible servers often reject Codex's
built-in `web_search` tool with HTTP 400 (#689). Providers with no `base_url`
or with an OpenAI (`openai.com`, `*.openai.com`) or Azure OpenAI
(`*.openai.azure.com`) `base_url` keep Codex's default. An explicit
`web_search` override in `config_overrides` (or `-c`/`--config web_search=…`
or `--search` in `args`/`extra_args`) always wins in either direction.

**Grok rules.** For `kind = "grok"` providers atr passes that same stable
prefix as the `--rules` value. Grok Build 1.0.89 `--help` defines
`--rules <RULES>` as "Extra rules to append to the system prompt".
`--append-system-prompt` is an alias. There is no rules-file flag
(`--rules-file` is an error; `--prompt-file` is the task prompt). atr reads
`<worktree>/.atr/system.md` and passes those bytes as one argument. The spawn
does not go through a shell, so quotes and `$` in the file stay literal.
Text longer than one OS argument (on Linux, 32 pages minus one byte) is
refused before spawn. Passing the path made Grok treat the path string as
the rules, so the system prompt never arrived. A `system_prompt_flag` other
than `--rules` or `--append-system-prompt` is still passed the path.
Grok keeps the rules in the session, so a resumed (`-r`) or forked turn gets
them back without a new `--rules`; Grok Build 1.0.116 ignores `--rules` given
again on `-r` (#625). With `plugin = true` a new session runs over
`grok agent stdio`, which has no `--rules`, so the prefix goes at the top of
the prompt instead, and `atr doctor --cache` says `prompt` for that provider.

**Antigravity CLI (`agy`).** For `kind = "agy"` atr runs
`agy --output-format stream-json --input-format stream-json --dangerously-skip-permissions`
with one stdin line `{"event":"user","message":{"content":...}}`. `-p` is not
used (streaming input drops it). Resume is `--conversation <id>` from
`conversation_id`. `--model` takes an `agy models` slug. Token usage is the
sum of the finished `step_update` usages (one per model call); `input_tokens`
already leave out `cache_read_tokens`. The terminal `result.usage` is the
running total of the whole conversation and is not stored (#524). A run
with no finished step (`--output-format json` in `args`, an older CLI, or a
failure before the first model call) stores that total only when the
conversation has one turn (`num_turns` 1, or, without that field, a run
that started a new conversation); on a resumed conversation its
tokens are not known, so it gets no usage row and counts as `unknown`, out of
every hit rate. agy has no system-prompt slot, so the stable prefix stays in
the prompt and `system_prompt_flag` is ignored. There is no dollar cost.
Plan quota comes from `agy usage --json` ([Plan usage](#plan-usage-read-only)).
Sign in by running `agy` (SSH prints a Google URL). Doctor does not start
that flow. When a run ends on a Gemini (or later family) quota limit, atr
cools only that model and retries the same task on the next
`fallback_models` entry (default `claude-sonnet-5-5-medium`, then
`claude-opus-5-5-medium`). A signed-in `agy models` listing has no OpenAI
id, so OpenAI is not in the default chain. The provider cools and fails over only after every model
in that list is cooling. A cooldown is per model, so a Gemini window does
not block Claude-on-agy. A plan quota (`error: Individual quota reached. Please upgrade your subscription … Resets in 1h27m34s.` on stderr, exit 3) is not per model: the provider cools until the stated reset and the task fails over without walking the chain (#361). `fallback_models = []` turns the chain off. Omit
the key to keep the default. The active model shows in `atr status` (name
column), `atr providers`, and the dashboard model cell.
```toml
[[provider]]
name = "agy"
kind = "agy"
fallback_models = ["claude-sonnet-5-5-medium", "claude-opus-5-5-medium"]
``` API-key mode is `modelProvider: "gemini"` in
`~/.gemini/antigravity-cli/settings.json` plus `GEMINI_API_KEY` (set/unset
only). ADC is `AGY_ADC_AUTH=true`. Docs:
<https://antigravity.google/docs/cli/headless>,
<https://antigravity.google/docs/cli/install/>.

OpenCode providers only: `allow_shell` (default `false`). When false, atr
denies the model's `shell`/`execute` tools (plus `subagent`, `question`,
`webfetch`, `websearch`, `external_directory`, and `skill`, so a worker never
loads skills that tell it to run commands it can't run) through
`OPENCODE_CONFIG_CONTENT`, and atr does every commit, push, PR and comment
itself. `allow_shell = true` keeps the shell for a trusted model; leaving the
worktree stays denied.

### Scratch files

```toml
[scratch]
drop = true          # default
revert_docs = true   # default
scope = "no_shell"   # default; "all" = every provider
```

**Scope.** By default this cleanup only runs for providers without a shell
(OpenCode without `allow_shell`, typically a local model). Claude, Codex,
Cursor, Grok and OpenCode with `allow_shell = true` keep every file they
create and every docs edit they make, as in v0.1.34. A frontier agent that
adds a root `pyproject.toml` or updates the README alongside a feature is
doing real work. Set `scope = "all"` to clean up after every provider.

After a successful run in a git worktree (and again right before atr commits
for a PR), atr deletes **new untracked** files the task never named (by path or
file name; attached files count as named) when they sit at the repo root or
have a scratch name anywhere (`debug*`, `scratch*`, `tmp*`, `simple_test*`,
`run_test*`, `verify_*`, `validate_*`, `final_*`, `*_verification*`, `*.orig`,
`*.rej`, `*.bak`, `*.swp`). Tracked files are never touched; new files with
ordinary names in subfolders (`src/new.rs`, `tests/test_new.py`) are kept.
Dropped paths are logged, kept in `.atr/dropped-scratch.txt`, and listed in the
PR body under "Dropped scratch files". This runs before verify, so a stray root
`test_*.py` can't be collected by pytest. Shadow runs are not pruned. Set
`drop = false` to keep everything the agent wrote.

`revert_docs` covers edits to **tracked** files, conservatively. A modified or
deleted tracked docs file (`README*`, `CHANGELOG*`, `CHANGES*`, `HISTORY*`,
`CONTRIBUTING*`, `LICENSE*`, `NOTICE*`, `AUTHORS*`, any `*.md`/`*.rst`/`*.adoc`,
anything under `docs/` or `doc/`) is restored from `HEAD` when the task never
names it and never mentions docs at all (README, docs, documentation,
changelog, …), and only if the run changed something else too, so a docs-only
task is never emptied. Code, tests and config files are never reverted, so a
legitimate fix is never broken. Restored paths are logged, kept in
`.atr/reverted-tracked.txt`, and listed in the PR body under "Reverted
unrequested edits", next to "Dropped scratch files". (Seen in practice: an
issue about `slugify` came back with `README.md` rewritten.)

### Verify retries

```toml
[verify]
max_retries = 1              # default: follow-ups after a failed check
no_shell_extra_retries = 1   # default: extra follow-ups for a no-shell provider
max_output_bytes = 65536     # default: output kept per check
```

When a check prints more than `max_output_bytes`, atr keeps the end, where test
runners and compilers report the failure, and starts it with
`…[truncated N bytes]…`. The agent's follow-up gets the same text, so a larger
value costs more tokens on every failed check. A handoff block keeps 4,000 bytes
per check so that it stays inside `[handoff] max_bytes`.

A provider with no shell (OpenCode with `allow_shell = false`) can't run the
tests itself, so atr's verify follow-up is its only test loop. It gets
`max_retries + no_shell_extra_retries` follow-ups (2 by default); every other
provider gets `max_retries`. Set `no_shell_extra_retries = 0` for the same
budget everywhere. Triage tasks never run verify: they are suggest-only and the
worktree is not their deliverable.

### Verify environment

Verify commands run the repo's code, so they don't inherit atr's own settings or
tokens. atr removes every `ATR_*` variable, every `*GH_TOKEN*` / `*GITHUB_TOKEN*`
variable, and the names set in `shadow.gh_token_env`, `telegram.bot_token_env`
and `mcp.token_env`. A check that needs one lists it:

```toml
[verify]
pass_env = ["GH_TOKEN"]      # default: []
```

### Guards: no-shell providers vs. every provider

Only for providers **without a shell** (OpenCode without `allow_shell`):

- `[scratch]` cleanup (default `scope = "no_shell"`);
- the **main-checkout guard**: if the main checkout's `git status` or `HEAD`
  changes during the run, the result is withheld (`BLOCKED <key>: …`, outcome
  `main_checkout_edit`, `needs_attention`). For a provider with a shell atr
  only logs a warning, because a person or another tool may be editing that
  checkout at the same time;
- `atr retry` drops the stored session so the retry starts fresh. A provider
  with a shell resumes its session, as in v0.1.34, unless the task is still in
  its planning run, which always starts fresh.

For **every** provider (Git worktree tasks; never shadow or the Telegram
assistant):

- the agent runs with `PWD` set to its worktree, and the prompt's `Repo:` line
  shows `owner/name (read-only reference…)` instead of the main checkout path;
- `--output pr`: atr commits any uncommitted edits, pushes, and opens the PR
  with `--base`/`--head` and a body it writes (Summary, Task, Changes, Agent
  notes). An agent that already pushed or opened the PR itself is fine. A run
  with no commits past the base branch opens no PR;
- `--output branch`: atr commits any uncommitted edits (same message and
  author as a PR; a clean tree is not an empty commit) and pushes the branch.
  It does not open a PR. If HEAD already matches its upstream, the push is
  skipped;
- a run that changed nothing for a `pr`/`branch`/`patch` task, or returned no
  text for an `issue_comment` task, is an honest **no-op**: `needs_attention`
  with `NO-OP <key>: …`, never success. `--check-only` / `check_only` is the
  exception: no file changes is outcome `checked` (done); file changes go to
  `needs_attention` with why `check-only task modified files` and are not pushed.
  That applies only to the worker's final outcome; a planner turn still
  succeeds and spawns the worker (which inherits `check_only`);
- `issue_comment` output is posted with `gh issue comment --body-file -`,
  sanitized (ANSI, control characters and tool-call markup removed) and capped
  at GitHub's limit (65,000 characters). Triage approvals keep a 4,000-character cap.

### MCP

```toml
[mcp]
enabled = true
token_env = "ATR_MCP_TOKEN"
token_file = "~/.config/atr/mcp.token"
```

Token setup, client configs and rotation: [REMOTE-ACCESS.md](REMOTE-ACCESS.md#mcp-over-http).

### Dashboard

`atr ui` opens the dashboard on this machine: it takes the port from `listen`, uses `127.0.0.1` when `listen` is a wildcard (`0.0.0.0`, `::`), checks `/health`, then runs `open` (macOS) or `xdg-open` (Linux desktop). Over SSH or without a display it only prints the URL; `--print` always only prints.

Which `listen` that is depends on the host, and `atr ui` says which page it picked:

| Host | `atr ui` opens | It prints |
|---|---|---|
| A hub service beside the worker (`hub.toml` beside the config, what `atr service install` sets up) | the hub's `listen` from `hub.toml` (`http://127.0.0.1:7421/` by default) | `the hub dashboard (every machine, the queue and usage), from …/hub.toml`, then `this machine's worker page: http://127.0.0.1:7420/` |
| One process that is the hub (`[hub] enabled = true`, `--role both`) | that config's `listen` | `the hub dashboard (…), from …/config.toml` |
| A worker only (no `hub.toml`; its service has `ATR_ROLE=worker`) | that config's `listen` | `this worker's own small page (load, slots and what runs now), from …/config.toml`, then the hub's address when `[hub_report] hub_url` is set |
| No hub | that config's `listen` | `this machine's dashboard, from …/config.toml` |

`atr ui` and `ATR_CONFIG=~/.config/atr/hub.toml atr ui` open the same page on a host with both services. A `hub.toml` that cannot be read, or has `[hub] enabled = false` or `[dashboard] enabled = false`, is not used: `atr ui` opens the page of the config it was given and prints the reason. A worker-only host is recognised by its installed service file (`ATR_ROLE=worker`); an `atr serve --role worker` started by hand is described as `this machine's dashboard`, the address is the same. `atr ui --print` writes only the address to stdout (one line, for scripts) and the lines about which page it is to stderr. When nothing answers at the address, `atr ui` prints it with `atr is not running at …` (`the hub is not running at …` for a hub service) and opens nothing.

```toml
[dashboard]
enabled = true
bind = "127.0.0.1"
```

Default page: `http://127.0.0.1:7420/`. On Tailscale:

```toml
listen = "<tailscale-ip>:7420"

[dashboard]
enabled = true
bind = "<tailscale-ip>"
```

The extra listener a `bind` other than `listen` opens is read-only and checks
`Host` (#555): the bind address or name, loopback, an exact `allowed_hosts`
entry and the machine's MagicDNS name are taken; any other name gets 403. Its
`tasks/<key>/result` links need the bearer token (the `/mcp` token): a task's
result and diff answer without it only to a request made on the machine
itself.

`public_url` (optional) is the link Telegram `/ui` sends. Unset: atr tries
`tailscale serve status --json`, then falls back to the local URL. Which
file the key is read from depends on the host: see the table below.

```toml
[dashboard]
public_url = "https://host-a.<tailnet>.ts.net/"   # default "": Serve address if found, else the local URL
```

Which file the key is read from depends on the host. The link is always to
the dashboard, and on a host that runs a hub as its own service (a `hub.toml`
beside the config, what `atr service install` sets up) the dashboard is the
hub's, while the Telegram bot runs in the worker:

| Host | `/ui` and the `/help` Dashboard button send |
|---|---|
| A hub service beside the worker | `[dashboard] public_url` from `hub.toml`. When `hub.toml` has none: the worker's own `public_url` (a host set up before this rule), else the Tailscale Serve address of the **hub's** port, else the hub's local address, marked local-only |
| One process (no hub, or `--role both`) | that config's `public_url`, else the Serve address of its own port, else its local address |
| A worker whose hub is on another machine (no `hub.toml`) | the worker's own `public_url`: set it to the hub dashboard's address |

So on a host with both services set the key in `hub.toml`:

```toml
# ~/.config/atr/hub.toml
[dashboard]
public_url = "https://<host>.<tailnet>.ts.net:8443/"
```

`hub.toml` is read at every `/ui`, so a change there needs no restart of the
worker. A `hub.toml` that cannot be read, or has `[hub] enabled = false` or
`[dashboard] enabled = false`, is ignored (the worker's log says why when it
cannot be read) and the worker's own key is used. The Tincan `dashboard=`
field of a task ping still comes from the config of the process that sends it.

If `bind` is not the listen host, serve also tries an extra read-only listener
on `{bind}:{port}` so submit/cancel stay on loopback.

The recommended way to reach the dashboard and `/mcp` from other devices is Tailscale Serve with `listen` left on loopback. See [REMOTE-ACCESS.md](REMOTE-ACCESS.md). The dashboard has no auth of its own.

What `/` shows depends on the process:

| Process | `/` | This machine's own page |
|---|---|---|
| Plain atr (no hub, `atr serve` or `--role both`) | this machine's page | `/` (and `/machine`), as before |
| Hub (`[hub] enabled = true`, role `hub` or `both`) | the [hub dashboard](hub-and-workers.md#hub-dashboard) for every worker (data: `GET /hub.json`) | `/machine`, answered only on the machine itself |
| Worker (`atr serve --role worker` / `ATR_ROLE=worker`) | the [worker's own small page](HUB.md#the-workers-own-page), answered only on the machine itself | off (`/machine` is 404); `/status` still answers for the hub |

```toml
[dashboard]
worker_page = true   # default false; --role worker only
```

A worker's own small page at `/` (name, up or draining, version, load and memory, slots, what runs now, last heartbeat to the hub) is on by default and needs no key. `worker_page = true` also keeps this machine's full page on a worker, at `/machine` (with its `/dashboard.json`). Both are answered only on the machine itself: a request from this machine to `127.0.0.1` that did not pass a proxy. A request that came through Tailscale Serve gets 404, and a worker ignores a non-loopback `bind` (it logs a warning). The key does nothing in the other roles. `enabled = false` turns every page off in every role, the hub dashboard and the worker's small page included.

When `listen` is loopback, atr rejects a `Host` header that is not `localhost`, `127.0.0.1`, or `::1` (DNS rebinding). Tailscale Serve still connects to loopback and sets `Host` to this machine's MagicDNS name. That exact `*.ts.net` name (from `tailscale status --json`, field `Self.DNSName`) is allowed. Any other proxy name must be listed exactly, with no wildcard:

```toml
allowed_hosts = ["dashboard.example.ts.net"]
```

`atr config set allowed_hosts '["dashboard.example.ts.net"]'` works. A `*` entry is dropped. Do not move `listen` off loopback to make Serve work.

### Telegram

```toml
[telegram]
enabled = true
allowed_chat_ids = [123456789]
# Optional. Empty = check from.id against allowed_chat_ids.
# allowed_user_ids = [123456789]
# Empty = every task event (today). Unknown names fail at load.
# A live host: only problems.
events = ["failed", "needs_attention", "stalled"]
# "all" (default) or "failures" (failed, needs_attention, held, cap-exhausted,
# waiting_for_input, upgrade_failed).
# alerts = "failures"
# Daily morning digest time ("HH:MM" in display_timezone, or "HH:MM <TZ>"). Empty = off.
# daily_summary = "04:00 UTC"
# Default false. true streams the assistant's partial reply into a Telegram
# `sendMessageDraft` while a turn runs (Bot API 9.3+, private chats, at most
# one update per second). If Telegram rejects it (400/404) atr stops trying and
# keeps the normal "thinking" message. Private-chat forum topics need no config:
# each topic (`message_thread_id`) gets its own assistant session `tg<chat>_t<id>`.
# stream_drafts = true
# Default false (#400). true: a task started from a chat (/add, /code, /test)
# reports failed / needs_attention and a check-only result back to that chat
# or Slack thread. Off: alerts work exactly as before.
# report_back = true
# Default false (#402). true: /model and /task_model pick this chat's
# provider/model and a soft default for tasks it starts (a soft model is used
# only while the run is on that provider; a limited provider still falls back).
# model_commands = true
# Plain-dir ops workspace for `/add host` (created if missing). Not a git
# worktree; separate from repo worktrees and the assistant throwaway repo.
# `mini_dir` is still accepted as a deprecated alias; host_dir wins if both set.
host_dir = "~/atr-ops"

# Best-effort deny rules for Telegram-originated runs and the host dir.
# Empty `rules` uses the built-in defaults (rm -rf, launchctl bootout/unload,
# git push --force/-f, git push --delete, git branch -D of main/develop and
# of each `protected_branches` entry, sudo). `wrapper` (off) PATH-prepends
# git/rm/launchctl/sudo shims. Not a hard guarantee — GitHub branch
# protection is the backstop.
# [telegram.deny]
# rules = []
# wrapper = false
# protected_branches = []   # more branches `git branch -D` refuses (letters, digits, . _ - /)
```

`events` filters task-lifecycle Telegram notifies (`start`, `finished`,
`verify_retry`, `failed`, `needs_attention`, `stalled`, `cap_reached`,
`fallback`, `cancelled`, `retry`, `held`, `planned`, `review`, `quota_skip`,
`compare`, `hook`, `waiting_for_input`, `upgrade_done`, `upgrade_failed`,
`human_prompt`, `login_health`, plus opt-in `cache_miss`). Empty sends every standard event
(excluding opt-in `cache_miss`, which only fires when listed explicitly).
`alerts = "failures"` keeps only `failed`, `needs_attention`, `held`,
`waiting_for_input`, `upgrade_failed`, `human_prompt`, `login_health`, and
run-time cap alerts with no resumes left (`all` is the default). A filter that
lists `stalled` but not `cap_reached` still delivers cap alerts (the text is
never stall / CLI hang / heartbeat). `daily_summary = "04:00 UTC"` sends a daily
digest once a day at that time (lists Needs you, Sent back, Still open, Done
with links, plus provider usage; Sent back holds the needs_attention tasks a
`[[repo]] owner` has). GitHub token-expiry
alerts, Telegram health alerts, the daily summary, and replies to
interactive commands are never filtered.

`events` and `alerts` both apply. A name that is missing from a non-empty
`events` list is dropped even when `alerts = "failures"` would keep it. With
`events = ["failed", "needs_attention", "stalled"]` and `alerts = "failures"`,
`held` alerts are not sent. Add `held` to `events`, or empty the list, to get
them.

To turn on the morning digest and failure-only alerts on a running host:

```sh
atr config set telegram.daily_summary "04:00 UTC"
atr config set telegram.alerts failures
atr doctor
```

`atr config set` reloads the service (SIGHUP), so no restart is needed.
`atr doctor` then prints two lines while Telegram is enabled:

```text
ok    telegram alerts        failures only: failed, needs_attention, held, cap_reached (no resumes left)
ok    telegram digest        daily at 04:00 UTC; last sent 2026-12-03
```

`telegram alerts` names what gets through both filters, and what the `events`
filter drops in failure mode. It is a warning when nothing can be sent.
`telegram digest` is `off (daily_summary is empty)` when unset, and a warning
when the value is not `HH:MM` or `HH:MM <timezone>` (that value sends no
digest). The digest goes out once per day, at the first check at or after the
set time. A host that gets the key after that time sends that day's digest
within a minute. The log line is `telegram daily digest: sending`.

The bot accepts updates only from a **private** chat whose `chat.id` is in
`allowed_chat_ids` and whose `from.id` is in `allowed_user_ids` (or
`allowed_chat_ids` when that list is empty). Groups, supergroups and
channels are ignored. In a private chat `chat.id` equals the user id, so
today's `allowed_chat_ids` keep working.

There is no `/sh` (or any other Telegram path that execs a shell).

`/add [repo|host] [--provider P] [--model M] [--agent A] <prompt>` queues a
task after **Confirm**. Omit the workspace for answer-only. `host` uses
`telegram.host_dir` (default `~/atr-ops`): a plain directory, created if
missing, stored as workspace kind `dir`. Host tasks get a `host-` key
prefix. `mhost` is not reserved: a repo named `mhost` is selectable, and
`/add mhost …` with no such repo is prompt text. `<repo>` must be an enabled
`[[repo]]` name (same git worktree and verify path as `atr add --repo` /
a GitHub-issue task; branch-only, no PR). A disabled repo is rejected.
iOS Smart Punctuation em/en dashes at the start of a flag token
(`—provider`, `–provider`, `—-provider`) are read as `--`.
`--provider` must be a configured `[[provider]]` name (typically grok,
claude, codex, cursor, spark). `--model` needs `--provider` and uses the
v0.1.41 strict-pin path (`submit_with_model`, `provider_hint` plus
`model_override`). `--provider` alone is a soft hint. `--agent` needs
`--provider` and is passed as `--agent` on grok and claude; other kinds
are rejected with a clear reply (never ignored). Unknown provider, model,
agent, or flag values fail fast.

Every Telegram path that queues a task (typed `/add`, an assistant-proposed
`ATR: /add …`) posts a summary (workspace, provider, model, agent, prompt
preview) with **Confirm** / **Cancel**. It queues only after Confirm from
an allowed private chat and user. Cancel or a stale button (pending
proposals are keyed by id, expire after 10 minutes, and are dropped on
restart) is a no-op with a short reply. Plain assistant Q&A (including
`@provider …`) does not need Confirm.

`@claude …` / `@codex …` (any configured provider name) runs that one
assistant turn on that provider. `/assistant <provider>` persists the
chat's default assistant provider in the state db; `/assistant` with no
argument shows it. The config default stays empty (= first available /
`telegram.assistant.providers` / `provider`; typically grok when that is
first).

`[telegram.deny]` is applied when atr builds the CLI command for a
Telegram-originated run (and for the host workspace at minimum):

| kind | mapping |
|---|---|
| grok | `--deny <rule>` per rule |
| claude | `--disallowedTools Bash(<rule>:*)` |
| codex | `-s workspace-write` (replaces `danger-full-access`) |
| cursor, spark / opencode | no vendor flag; optional `wrapper` shims still apply |

These flags and shims are best-effort. A vendor CLI can ignore them.
**GitHub branch protection is the hard backstop** for force-push and
branch deletion. Do not treat deny rules as a guarantee.

Every outbound Telegram text (assistant replies, task output, notifications,
`/config` and `/status`) is run through `redact_secrets`: GitHub
`ghp_`/`github_pat_` tokens, long `sk-` keys, Telegram bot tokens
(`digits:35+` alphanumerics), `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=`
assignments, and Bearer headers. Short or ordinary text is left alone.

`/add` also accepts `--labels a,b` (typed or `ATR: /add … --labels …`).
The flag is optional. Without it the Confirm summary is unchanged. With it,
atr uses the same one-class rule as `atr add --labels` (`more than one class
label: a, b (one allowed)` is refused before Confirm). The Confirm summary
adds `labels:` and the class list that will pick the provider
(`class atr:test: claude > grok`, or `(no class list — global order)`).
Chat turns themselves still use `[telegram.assistant] providers`.

**One bot token, one receiver.** Turn `[telegram] enabled` (and `[slack]
enabled`) on in one config per token. On a host with a hub service that is
either `config.toml` (the worker service; the default after
`atr service install`) or `hub.toml` (the hub service runs the bot), never
both. `atr service move-bot hub` moves it from `config.toml` to `hub.toml` in
one step (`move-bot worker` moves it back), and `atr doctor` fails its
`chat bot` line when one token is on in both files. A second atr on the same host with the same token turned on does not
poll or open a socket: a lock file beside its config
(`.atr-telegram-bot-<hash>.lock`, `.atr-slack-bot-<hash>.lock`; a hash, never
the token) is taken, and it logs an error every 10 minutes until the first one
stops, then takes over. It still sends its own alerts. A poller on another
host gets HTTP 409 from Telegram, which atr logs as an error. A bot in the hub
service (`--role hub`) runs the hub commands there, hands task commands to a
worker (with `[hub] command_token_file`), and hands chat with the assistant,
its commands and `/watch` to the worker that runs the assistant (`[hub]
assistant_worker`, below). With
`enabled = false` and `bot_token_env` plus `allowed_chat_ids` still set, a
process sends its alerts without polling. A hub with its bot on also sends
the task alert cards of the workers that report to it and have no bot of
their own (`[telegram]` and `[slack] enabled = false`); a worker sends a card
itself only when the hub refuses it, has not taken it in 10 minutes, or is
older. No setting: it follows from where the bot is on. A Slack DM or thread
reply for a task started from Slack needs only `[slack] bot_token_env` and the
token, not `enabled`. Details:
[hub-and-workers.md](hub-and-workers.md#the-chat-bot-in-the-hub-service).

### Telegram agent (`[telegram.agent]`)

Off unless `enabled = true`. Deleting the table is the off switch: no new
commands, no memory, no extra status or doctor line, and dashboard JSON has
no `telegram_agent` field. The assistant chat list is unchanged.

```toml
[telegram.agent]
enabled = false
name = "atr"                 # empty = atr
personality = ""             # empty = built-in persona (concise operator for the owner); seeds SOUL.md
persona_file = ""            # wins over SOUL.md and personality; a file that looks like a secret is ignored
allow_issue_labels = false   # /label and ATR: /label
status_inject_chars = 4000   # cap on the live status block

[telegram.agent.memory]
enabled = false
dir = ""                     # empty = <worktree_root>/_src/assistant/memory
max_inject_chars = 12000     # total cap when per-section budgets below are unset
# Optional separate per-section budgets (unset = reserved shares of max_inject_chars):
# facts_inject_chars = 4000
# log_inject_chars = 4000
# context_inject_chars = 24000
# context_digest_chars = 4000
log_days = 7
context_files = []           # read-only extras (files, dirs, or *.md globs), never written
context_digest_files = []    # read-only extras compacted into a digest (e.g. rulings/*.md)
```

When it is on, the assistant has a name and persona in the stable prompt,
followed there by the stable context: a `## Memory (atr)` block (facts,
topic notes, `context_files`, digest) and the `## Shared brain` block. They
are built the same way every turn (fixed order, no clock), so the prefix
hash stays put and the provider caches them with the session; an edit
(`/remember`, a brain pull with changes) moves the hash once and the next
turn starts a fresh session with a short chat summary (#400 prompt
caching). After the variable marker come only what changes every turn:
`## Who you are talking to`, `## Recent turns (atr log)` and
`## atr status (live)`. Memory is `MEMORY.md`
(one UTC-dated bullet per fact) and `log/YYYY-MM-DD.md` on the host. The
directory is mode 0700, files 0600, and a local git repo with no remote
(committed after each write, never pushed). Facts, logs, `context_files`, and
optional `context_digest_files` each get separate reserved budgets, with
context injected last so large context files never drop remembered facts.
When per-section budgets (`facts_inject_chars`, `log_inject_chars`,
`context_inject_chars`, `context_digest_chars`) are unset, `max_inject_chars`
is split across active sections with spare budget flowing to facts and context
ahead of noisy logs. `/remember` and `ATR: /remember`
save a fact with no Confirm. `/forget <n>` asks Confirm. Text that still
looks like a token, key, or password is refused and not stored. Turn-log
lines are redacted the same way.

With memory on, the memory dir also holds (#400):

- `SOUL.md`: the persona (name, role, tone, how it works). It is created
  from `personality` (or the built-in persona) the first time and is the
  persona from then on, unless `persona_file` is set. `/soul` shows it;
  `/soul add <line>` and `/soul set <text>` change it after Confirm (the
  assistant may propose them as `ATR:` lines; the owner still confirms).
  It is in the stable prompt, so the next turn starts a fresh session.
- `<topic>.md`: details on one topic, one UTC-dated bullet per line, from
  `/note <topic> <text>` or `ATR: /note …` (like `/remember`: no Confirm in
  Telegram, a Confirm card in Slack;
  topic is `a-z`, `0-9`, `-`). The newest lines of each topic go into the
  memory block under `### Topics` (at most 1500 characters).

Optional shared brain (#400): team rulings and notes from a git repo that
every chat turn reads, with the agent on. Off by default.

```toml
[telegram.agent.shared_brain]
source = ""                  # git URL (ssh or https) or a local path; empty = off
branch = "main"              # empty = main
subdir = ""                  # only *.md under this folder; empty = the repo root
interval = "30m"             # pull this often, and when a chat session starts
inject_chars = 6000          # characters of the brain in a turn's context
```

atr clones `source` into `<worktree_root>/_src/assistant-brain` and pulls it
(fetch + hard reset to `branch`) every `interval` and when a chat turn starts
a fresh session, always on a background thread. Every `*.md` under `subdir`
goes into the stable prompt prefix as `## Shared brain`, redacted;
a file that looks like a secret is left out. A pull that fails (offline, no
access) logs `shared brain pull failed (the chat keeps its last copy)` and
never delays a reply. A local folder that is not a git repo is read in place.
Credentials are never stored by atr: use an SSH key or a credential helper
the host already has (`BatchMode`, no prompt). Nothing is written back
unless the owner confirms `/brain note <file.md> <text>` (typed, or proposed
by the assistant as an `ATR:` line): atr pulls, appends `- <date> <text>` to
that file under `subdir`, commits as `atr assistant` and pushes to `branch`;
on any failure the clone is reset and nothing is left behind. `/brain` shows
the source (without credentials), commit, last pull and last error;
`/brain pull` starts a pull now (or says one is already running). A
`subdir` that is a symlink, and links inside the brain, are never read.

`/hosts` (aliases `/hub`, `/swarm`) prints workers, queue and host load with no LLM turn, with the agent on or off. `/whoami` prints
the name, the chat provider list, and whether memory is on. `/label <repo>
<issue> <label>` (Confirm) is refused unless this host is a hub, the repo
is a hub repo, the label is a hub intake label, and the issue does not
already carry another class or intake label. One `gh issue edit --add-label`
runs after Confirm. The bot token is not read into memory.

Only when the agent is on, `atr status` and `atr doctor` add
`telegram agent: on (<name>, memory <dir>, N facts, M log days)`. Doctor
warns when the memory directory exists and is not mode 0700. Dashboard JSON
gains `telegram_agent` with `{name, memory, facts, log_days}` and never the
memory text.

Example (chat on grok then agy; work routed by class list; memory on
the hub host). Existing installs leave this whole table out.

```toml
[telegram.assistant]
enabled = true
providers = ["grok", "agy"]

[telegram.agent]
enabled = true
name = "atr"
allow_issue_labels = false

[telegram.agent.memory]
enabled = true

[labels."atr:test"]
providers = ["claude", "grok"]
priority = 0

[labels."atr:code"]
providers = ["claude", "agy"]
strict = true
priority = 10

[hub]
enabled = true
intake_labels = ["atr:go", "atr:test", "atr:code"]
```

Every chat turn also gets, with the agent on or off (#400):

- **Knowledge pack**: the atr docs (`README.md`, `CONFIG.md`,
  `HOW-IT-WORKS.md`, `TROUBLESHOOTING.md`, `USAGE.md`, `HUB.md`,
  `hub-and-workers.md`), the operator skill (`skills/atr`, the same file as
  the `atr-operator` plugin skill) and the hub skill (`skills/atr-hub-ops`),
  built into the binary and written under `knowledge/` in the chat's
  worktree before each turn, with `knowledge/KNOWLEDGE.md`
  (`docs/assistant/KNOWLEDGE.md`) as the map. The prompt points to it.
- **Read-only diagnosis**: an answer line `ATR: /diag <command>` makes atr
  run `atr --config <this config> <command>` (for `hub cycles` and
  `worker list`, the `hub.toml` beside it when there is one) and queue the
  output as the chat's next turn, so the assistant explains it. Allowed:
  `status`, `doctor`, `tasks [<key>] [--verbose] [--repo <repo>]`, `usage`,
  `logs [--task <key>]` (last 80 lines), `slots`, `providers`, `repos`,
  `hub cycles [--all]`, `worker list`; anything else (`tasks rm`,
  `providers move`, `hub reset`, other flags) is refused before it runs.
  At most 4 commands an answer, 6000 characters each, redacted, and 2
  diagnosis rounds in a row for one question. Actions (`/retry`, `/cancel`,
  `/pause`, `/resume`, `/enable`, `/disable`, `/config set`) stay Confirm
  cards.

Exception-only task supervision (`[telegram.watch]`, #402). Off by default:
with `enabled = false` watch reads and writes nothing. With it on, `/watch on`
sends the messages to the chat (Telegram chat, Slack DM or thread) where it is
typed (default: the first owner's Telegram chat, else the first allowed chat),
`/watch off` pauses it, `/watch` shows the state.

```toml
[telegram.watch]
enabled = false
stuck_after = "2h"             # running (or queued) longer than this is "stuck"
quiet_hours = ""               # e.g. "23:00-07:00" in the display time zone: held until it ends
auto_actions = []              # default none; ["retry_flake"] = one automatic retry per task on an infra flake
pr_check_interval = "10m"      # how often open pull requests are checked for ready-to-merge
max_turns_per_day = 20         # assistant turns for incidents per UTC day; past it, plain cards
```

While watch is on, the assistant speaks only on an exception, with ONE
message per incident and at most one per task per hour: a task failed, needs
attention, is stuck past `stuck_after`, hit a usage limit and failed over, or
its pull request is ready to merge (open, every check passed and the hub's
CLI review status `<[hub] review_status_prefix>/review-cli`, default
`atr/review-cli`, a success; the link plus the head commit, the number of passed
checks and every commit status with its state, once per head commit). For
the other incidents atr asks the assistant for a short diagnosis with the
task's context (repo, provider/model, status, last outcome, output tail as
data, issue/PR, and atr's guess: code, infrastructure flake or quota); its
reply carries **Retry**, **Switch provider** (the next enabled provider, after
Confirm), **Cancel** and **Show log**. With the assistant off, or when its
turn fails, a plain card with the same buttons goes out. No LLM runs between
events. Actions need the owner's tap (the existing Confirm cards); the only
automatic one, `retry_flake`, is off unless listed: one retry per task when
the failure text looks like an infrastructure flake (network, runner setup,
service unavailable), never while intake is paused, never on a proof/test
lane and never on an issue-driven task. Watch never labels, merges or
comments on GitHub. Past `max_turns_per_day` an incident gets a plain card
with the same buttons and no LLM turn. A limit hit already fails over by itself.
Chat sessions, the TUI and shadow runs are never supervised, so a watch turn
cannot set off another. While watch is on its message replaces atr's own
Telegram/Slack alert for the same event (Tincan pings are unchanged). Watch
never changes host config, services, or repos atr does not have.

**On a hub (#513).** Watch reads the tasks of the process that runs it, and a
hub-only service has none: the tasks live on the workers. With
`[telegram.watch] enabled = true` in `hub.toml` (and the hub's chat bot on) the
hub watches the workers' tasks from what they already report, and the workers
need no watch config: a worker's `fail` report of a `failed` or
`needs_attention` task (it carries the last run's outcome and the end of the
error) and its alert cards for `failed`, `needs_attention` and a limit
fallback (the incident takes the card's place); a worker task `running` or
`queued` past `stuck_after` (from the worker's `/status` rows, else from the
time of its `start` / `queue` report, counted only in a report with the hub's
key); a worker task's pull request (`pr_url`
in `/status`) that is ready to merge. Incidents are keyed `<worker>/<task>`,
told once, held during `quiet_hours`, and plain cards (the hub runs no
assistant turn). Their Retry / Switch provider / Cancel / Show log buttons go
to the worker that ran the task. `retry_flake` sends `/retry <task>` to that
worker over `POST /worker/chat` (the key of chat `/retry`, `[hub]
command_token_file`) and taps its Confirm, once per task (counted only when
the worker answers `retried <task>`), and only for a failure from a report that
carried the hub's key (`[hub_report] command_token_file` on the worker),
never for a proof/test lane; while the worker still holds the failed run it
waits up to 15 minutes and tries again. A second flake of the same task is
reported, not retried. A worker that runs
watch itself says so in its heartbeat (counted only in a report with the hub's
key) and the hub leaves its incidents to it, so one incident is told once.
With watch off on the hub nothing changes. See
[HUB.md](HUB.md#watch-on-worker-tasks).

The assistant's items (`[telegram.items]`, #402). Off by default: with
`enabled = false` atr never creates, reads or writes the items tables.

```toml
[telegram.items]
enabled = false                # a durable list of what the assistant took on
```

An item has a title, what "done" means, a status (`in progress`, `waiting`,
`needs you`, `done`, `cancelled`), links to tasks, pull requests and issues,
comments, a question with up to four quick-reply options while it needs you,
and when it was created, changed and closed. Items live in the state db of
the process that runs the chat bot (the worker's `config.toml` in a default
install, `hub.toml` when the bot runs in the hub service): set the switch in
that file. The tables are made on the first item and are not a schema step,
so `atr rollback` and an older atr are unaffected. Text is stored with
token-shaped strings replaced. `atr doctor` shows `items on` with the number
of open items and how many need you, and warns when items are on but neither
`[telegram]` nor `[slack]` is, or when the items cannot be read (a warning
only: tasks are never affected).

Commands (Telegram, and Slack as `/atr <command>` or `/<command>` in a DM;
in the `/` menu and `/help` only while items are on):

- `/items` lists the open items, newest change first (`/items all` adds the
  closed ones), with how many need you.
- `/item <n>` shows one: status, what done means, the open question, links
  and the newest notes. `/item <n> note <text>` adds a note; `/item new
  <title> [| what done means]` adds an item by hand.
- `/done <n>` marks it done.
- `/needs_you <n> [question [| option | option …]]` (also `/needs-you`)
  marks it as needing you; up to four options become quick-reply buttons.
  A tap keeps the answer as a note (`answered: <option>`) and puts the item
  back to in progress (an answer of `Done` closes it); a button from an
  older or already answered question changes nothing.

With `[slack] word_commands` on, the plain words work in a Slack DM too:
`items`, `items all`, and `item`, `done` or `needs-you` followed by an item
number (`done 3`, `item 3 note …`, `item new …`). "done" alone, or followed
by anything other than a number, stays chat. With owners listed
(`[[telegram.agent.owner]]`, which needs `[telegram.agent] enabled`) only an
owner may use the items commands and buttons; otherwise the chat allow-list
decides, as for every command. With items off, the commands answer `items
are off; set [telegram.items] enabled = true` and read nothing, and the
Slack words are chat as before. The commands work in the hub service too
when the bot runs there: they read and write that process's own state db,
and nothing is forwarded.

The assistant and task events (while items are on):

- Every task started from a chat (`/add`, `/code`, `/test`, or the Confirm of
  the assistant's proposal) gets an item with the task's title, linked to
  the task before it is queued (a task that then cannot be queued cancels
  its item), and the `queued …` line names it (`· item #3`).
- The task's events update its items, each with a note by `atr`: a start
  puts them in progress; a finish that rests (`waiting`) asks the owner in
  the chat or thread the request came from, `Task <key> finished. Is this
  done?`, with **Done** and **Not yet** buttons (Done closes the item); a
  failure or needs attention marks them as needing you (the task's own
  alert keeps its buttons); a cancel adds a note. The question is sent on
  its own thread, and an error in the items store is logged and shown by
  `atr doctor` (`last error (last 24 hours)`): the task runs on as before.
- The assistant's prompt says how to use items (a stable block, only while
  on) and each chat turn lists the open items asked for in that chat or
  thread (up to 10, after the cached part; never another chat's items, so a
  guest in another allowed chat does not see the owner's). The assistant may add `ATR: /item new <title> | <done means>`,
  `ATR: /item <n> note <text>` and `ATR: /needs_you <n> <question> |
  <option> | …` lines; it never closes an item (`/done` is not one it can
  drive). Those lines see and change only the items made in that same chat
  or thread, and their notes are by `assistant`. With owners listed they
  run only in an owner's own chat: a Telegram chat whose id is an owner's,
  or a Slack DM whose person is an owner (a Slack channel thread is shared,
  so its replies drive no items then). A quick-reply answer is a note on
  the item, which the assistant sees in its next turn.
- In the hub service the bot starts no tasks, so its items get no task
  events. A hub proof (`/test <repo> #<n>`) runs through GitHub labels and
  gets no item. The done question goes to the Telegram chat, not to a
  forum topic in it.

The dashboard (while items are on): the page of the process that runs the
bot shows an **Items** box, with the Work box's look (compact when short,
scrolling inside when long, one block per row on a phone). It lists the
open items (those that need you first, then the newest change), each with
its status, what is next (the open question and its options, or what done
means), how many tasks, pull requests and issues it links, and when it last
changed, then the items closed in the last 7 days. No task keys. The
Items box has no action buttons. The rest of the page can still change
the view (theme, tabs, filters) and stays
read-only. Where it shows: the hub dashboard (`/`
of the hub service) when the bot runs in the hub service, and this machine's
page (`/`, or `/machine` on a hub) when the bot runs in a single process.
With the bot in the worker service of a split host the items are in the
worker's state db, which the hub page does not read: use `/items` in chat
(or `[dashboard] worker_page = true` and the worker's `/machine` page).
While items are off, `hub.json` and `dashboard.json` have no `items` key and
the box is hidden.

With an [assistant roster](#assistant-roster) each item belongs to one bot:
"the items" above are then those of the chat's bot (see there).

Reminders and automations (`[telegram.automations]`, #402). Off by default:
with `enabled = false` atr never creates, reads or writes the automations
table and the notify tick does nothing for them.

```toml
[telegram.automations]
enabled = false                # reminders the bot sends at a time
pr_check_interval = "5m"       # how often a /when pr wait checks the pull request (at least 1m)
```

- `/remind <when> <text>` sets a reminder. `<when>` is `17:00` (today, or
  tomorrow once 17:00 has passed), `today 17:00`, `tomorrow 09:00`,
  `2026-12-24 09:00` or `in 30m` / `in 2h` / `in 1h30m`, in the display time
  zone (`display_timezone`). An optional `me` and `at` before it and `to`
  after it are read too: `/remind me at 17:00 to call back`. At most 366
  days ahead. The reply says when it is due and how long until then.
- `/automations` lists the active ones, soonest first (`/automations all`
  adds the sent and cancelled ones); `/automation <n>` shows one and
  `/automation <n> cancel` drops it.
- With `[slack] word_commands` on, the plain words work in a Slack DM:
  `remind` followed by a time (`remind me at 17:00 to …`; "remind me what we
  did" stays chat), `automations`, `automation <n> [cancel]`.
- The notify tick of the process that runs the bot (between Telegram polls,
  so within about half a minute of the time) sends each due reminder once to the chat or thread it was set in:
  `⏰ Reminder #3: call back`, with `(late: it was due at …)` when atr was
  down at the time. It is marked sent before it is sent, so it goes at most
  once (a send that Telegram or Slack drops is not tried again). A reminder is plain text from atr: no LLM turn, no tokens, no slot.
- The assistant's prompt says how to set one (only while on), and it may
  add `ATR: /remind <when> <text>` and `ATR: /automations`; those see only
  the reminders of their own chat and, with owners listed, run only in an
  owner's own Telegram chat or Slack DM (the rule of the items lines).
- With owners listed (`[[telegram.agent.owner]]`, which needs
  `[telegram.agent] enabled`) only an owner may use the commands. With
  automations off they answer `automations are off; set
  [telegram.automations] enabled = true` and read nothing, and the Slack
  words are chat as before.
- The table lives in the state db of the process that runs the bot (set the
  switch in that file); the hub service sends them too when the bot runs
  there. `atr doctor` shows `automations on` with the number of active ones,
  and warns when automations are on but neither `[telegram]` nor `[slack]`
  is, or when the tick failed in the last 24 hours (a warning only).
- With an [assistant roster](#assistant-roster) each automation belongs to
  one bot and is sent as that bot; "the reminders of their own chat" above
  are then those of the chat's bot (see there).

"Tell me when …" waits, told once to the chat or thread that asked:

- `/when task <key> [note]`: when the task ends: it finished (with its pull
  request link when it has one), failed, needs attention or was cancelled.
  A finish with more messages queued is not the end. It comes from the
  task's own events (the scheduler's notify path, like items): no polling,
  sent on its own thread so a slow chat never holds a task. A task that has
  already ended, or an unknown key, sets no wait.
- `/when pr <ref> [note]`: when the pull request's checks and commit
  statuses are all green, or they finished with a failure, or it was merged
  or closed. `<ref>` is `owner/repo#12`, `<[[repo]] name>#12`, `#12` (when
  one `[[repo]]` has a GitHub repo) or its URL. The notify tick checks it
  with one `gh pr view` every `pr_check_interval` (at most 3 pull requests a
  tick, 20 seconds each), with the GitHub token atr uses for that repo; a
  check that cannot be read is tried again next time. After 14 days the wait
  says so and stops.
- They are listed in `/automations` and cancelled with `/automation <n>
  cancel`. With `[slack] word_commands` on, `when task <key>` (a key has a
  dash) and `when pr <ref>` (with `#N` or a GitHub URL) work as plain words.
  The assistant may add `ATR: /when task <key>` and `ATR: /when pr <ref>`
  under the same rules as its reminders. A wait never acts: it only tells.

Repeating reminders: `/every <schedule> <text>` sends the text on a
schedule until `/automation <n> cancel`. `<schedule>` is `day 09:00` (also
`daily`), `weekday 09:00` (Monday to Friday), `monday 10:00` (any day, short
names too) or an interval `2h` / `30m` / `1h30m` (from 15 minutes to 7
days), with an optional `at` before the time and `to` before the text:
`/every weekday at 09:00 to post the standup`. Times are in the display
time zone. The notify tick sends `🔁 #n: <text>` to the chat or thread it
was set in and moves it to its next time, counted from now: after downtime
it is sent once, not once for every time it missed. Like a reminder it is
plain text from atr, with no LLM turn. `/automations` shows `every day at
09:00 · next …`; with `[slack] word_commands` the word `every` followed by
a schedule works in a Slack DM ("every time I ask" stays chat); the
assistant may add `ATR: /every …`.

The assistant's local skills (`[telegram.skills]`, #402). Off by default:
with `enabled = false` atr never reads the folder.

```toml
[telegram.skills]
enabled = false
dir = ""                       # empty = ~/.config/atr/assistant-skills
```

A skill is a small markdown how-to the operator writes for this host
(release steps, troubleshooting, how to cut a pull request): `<name>.md` in
the folder, or `<name>/SKILL.md` in a folder of its own. The name is
letters, digits, `-` and `_`. The description is the `description:` line
of a leading `---` block, else the first line that is not a heading. At most
50 skills of up to 20 KB each are used. Links are never followed, and a file
that is too large, linked or oddly named is left out (`atr doctor` names
it). Token-shaped strings are replaced in what the assistant reads.

While on, before each chat turn atr copies the skills into the turn's
workspace under `knowledge/local-skills/<name>.md`, next to the built-in
knowledge pack, and drops any file there that is not a skill. The cached
prompt prefix lists each skill with its description, so the assistant reads
the one a question needs. The list changes only when the folder does. atr
never writes to the folder, and the chat cannot change it. Switched off,
an old copy in the workspace is removed and the prompt has no list.

`/skills` lists them (and what was left out) and `/skill <name>` shows one,
in Telegram and Slack, owner only, in the `/` menu and `/help` only while
on. `atr doctor` shows `skills on` with how many, and warns when the folder
is missing or a file was left out.

The suggestions pass (`[telegram.suggestions]`, #402). Off by default: with
`enabled = false` nothing runs and no token is spent.

```toml
[telegram.suggestions]
enabled = false
every = "24h"                  # how often (at least 1h)
focus = ""                     # what to look at, in plain words; empty = the whole host
max_turns_per_day = 2          # assistant turns per UTC day for suggestions (the token budget)
```

Every `every` (the first one interval after it is switched on), the
notify tick of the process that runs the bot queues one assistant turn in
the owner chat. The chat is where `/suggestions on` was typed, else the
first owner's Telegram chat, else the first allowed chat. The turn's
message asks for at most three short next steps about `focus`, using only
the live status every chat turn already carries and the knowledge files,
or "Nothing to suggest right now." The pass is read-only: a turn that
answers only the pass drives no `ATR:` line and no `/diag` follow-up, so
nothing runs from it. When the owner's own message joins the same turn
(sent while the pass waited), that turn keeps the normal command path.
The day's budget and the next time are each taken in one transaction, so
two ticks or two processes on one state db never both run a pass.

- It needs the assistant on (`[telegram.assistant] enabled`); `atr doctor`
  warns otherwise. A hub service runs no tasks, so it plans and queues no
  pass there; a bot in the hub service hands `/suggestions` to the worker that
  runs the assistant (`[hub] assistant_worker`), which plans the passes with
  its own settings.
- It is a normal chat turn: it takes no worktree slot, does not count
  toward a provider's `max_parallel`, and waits when real work fills the
  provider.
- At most `max_turns_per_day` turns a UTC day. A pass that finds the
  budget used waits a full `every`. A chat that has a turn queued or
  running is tried again on the next tick, and no pass is stacked on it.
  A pass that finds the assistant off stays due too: it runs on the first
  tick after the assistant is back on, not a full `every` later.
  `/suggestions now` moves the next pass one `every` ahead with the same
  claim as a tick, so a `now` and a due tick never both queue a pass.
- `/suggestions` shows the state, next time, focus, chat and today's
  budget. `/suggestions on` (also sets the chat to this one), `/suggestions
  off` (pause) and `/suggestions now` (one pass now, from the budget) are
  owner-only.
- `atr doctor` shows `suggestions on` with `N of M turns today` (and
  `paused with /suggestions off` while paused), and warns when the
  assistant is off or the tick failed in the last 24 hours.

Session and answer rules for the chat (#400):

```toml
[telegram.assistant]
# A stored CLI session idle longer than this, or longer than the provider's
# prompt-cache window (`cache_window`, claude 5m, others 1h; or the keep-warm
# ttl), is not resumed: the turn starts a fresh session with a short summary
# of the chat instead of re-reading a cold session. "0" = never by age.
# A session whose stable prompt prefix changed always starts fresh.
session_max_idle = "1h"
```

With neither `providers` nor `provider` set, the chat uses Grok Build first
(every `kind = "grok"` provider), then the other providers in file order, and
moves down that order when a provider is busy, cooling or limited. A run that
exits cleanly without an answer is `empty_reply`, never success: it is retried
on a fresh session (when it had resumed one), then on the next provider, and
only then reported as `assistant gave an empty answer`. See
[HOW-IT-WORKS.md](HOW-IT-WORKS.md#telegram).

A Telegram assistant task (`tg<chat>`) that hits its timeout or stall fails
only that run. The chat is told it timed out. The provider is not marked
degraded and other tasks are not retried or failed over. Normal tasks keep
today's stall degrade / resume / failover behaviour.

### Assistant roster

Optional, off by default (#673). With no `[[telegram.bot]]` entry the
assistant is exactly the single assistant above. Each `[[telegram.bot]]` is a
named assistant in the same atr process, with its own persona, memory folder
and chats:

```toml
[[telegram.bot]]
name = "alpha"                              # unique; a-z, 0-9, _ and -
persona_file = "~/.config/atr/bots/alpha/SOUL.md"   # empty = SOUL.md in memory_dir, else the built-in persona
memory_dir = "~/.config/atr/bots/alpha/memory"      # empty = <worktree_root>/_src/assistant-bots/assistant-alpha/memory
telegram_chats = [111111111]                # private chats this bot answers on the shared [telegram] bot
slack_channels = ["D0AAAAAAA"]              # Slack DM / channel ids, or "C0CCCCCCC/1700000000.000100" for one thread
provider = "claude"                         # empty = [telegram.assistant]; the providers list stays the fallback

[[telegram.bot]]
name = "beta"
telegram_chats = [222222222]
token_env = "ATR_TELEGRAM_TOKEN_BETA"       # its own Telegram bot; the token itself goes in shadow.env
# token_file = ""                           # or a file holding that token
```

- **The config is the only list of bots.** The state db only records which
  bot a chat session, item or automation belongs to (a `bot` column; rows from
  before the roster belong to the default assistant).
- **One bot per chat.** The load fails with a clear error when two bots share
  a name, a Telegram chat or a Slack channel / thread entry, or a Telegram
  token source (or reuse the shared `[telegram]` token), when two token
  sources hold the same secret (checked when both can be read), or when a bot with
  its own token lists a chat that is also in `allowed_chat_ids` or
  `chat_id_file` (that chat
  would get the shared bot's alerts from the roster bot). A `channel/thread_ts`
  entry is more specific than a plain channel entry and wins for that thread.
- **Chats that match no bot** keep the single assistant (`allowed_chat_ids`,
  `[slack]`). A bot's Telegram chats are served even when they are not in
  `allowed_chat_ids` (private chats only; the person is the chat). Alerts and
  the daily summary still go to `allowed_chat_ids` only. Slack still needs the
  usual `[slack]` allow settings (`allowed_user_ids`, `mention_channels`); the
  roster only picks which bot answers there.
- **Own Telegram token.** A bot with `token_env` / `token_file` polls its own
  bot; its chats are answered and messaged only through that token (an
  update for one of its chats that reaches the shared bot is skipped). Every
  other bot shares the `[telegram]` token and is reached by chat id.
- **Provider** per bot is optional: it comes first, then
  `[telegram.assistant] providers` as the fallback list. Empty = the assistant
  default.
- **Items belong to a bot** (with `[telegram.items]` on). An item made in a
  bot's chat, by `/item new`, by the assistant, or for a task started there,
  is that bot's. In a chat, `/items`, `/item`, `/done`, `/needs_you` and the
  quick-reply buttons see and change only the items of that chat's bot; any
  other number answers `no item #<n>`. Chats that match no bot have the
  default assistant's items, which include every item from before the
  roster. A task's events update the item of the bot that started it, and the
  "Is this done?" question goes to that bot's chat through that bot's token.
  If the chat an item was asked for in has moved to another bot, the question
  goes to a chat of the item's own bot instead (with owners listed, only to an
  owner's Telegram chat), or nowhere when it has none. Items of a bot removed
  from the config stay in the state db, unseen in chat, until a bot of that
  name is back. `atr doctor` and the dashboard's Items box still count and
  show the items of all bots together.
- **Automations belong to a bot** (with `[telegram.automations]` on). A
  reminder, a repeating one (`/every`) or a "tell me when" wait set in a
  bot's chat, typed or by an `ATR:` line of that bot's reply, is that bot's.
  In a chat, `/automations` and `/automation <n> [cancel]` see and change only
  that bot's; any other number answers `no automation #<n>`. Chats that match
  no bot have the default assistant's, which include every automation from
  before the roster and keep today's chat. When one is due it is sent as its
  bot: to the chat it was set in, through that bot's own Telegram token when
  it has one, with the config as that bot sees it (persona, memory folder,
  provider). It is still plain text with no LLM turn, so it uses none of the
  bot's daily budget, has no escalation class and touches no item. If its
  chat has moved to another bot since, it goes to a chat of its own bot: its
  first Telegram chat, else its first Slack entry (with owners listed, only
  an owner's Telegram chat of that bot), as an item question does. When the
  bot has no such chat it is not sent and counts as sent all the same (a
  reminder or wait ends, a repeating one moves to its next time; adding a
  chat later does not send it again; `automations: no chat of its bot to
  tell` in the log). One of a bot removed from the config
  stays active and unsent until a bot of that name is back; a `/when task`
  wait whose task ended in the meantime is told then, once, with the first
  end it missed. A command typed
  in a chat acts for the chat's bot; an `ATR:` line acts for the bot the
  reply's run ran as, so if the chat moved to another bot during that run,
  the automation is the old bot's and the chat's typed `/automations` does
  not list it. `atr doctor` still counts the automations of all bots
  together.
- **Shared:** skills (`[telegram.skills]`), the shared brain, owners, the
  automations settings, and the items, watch and suggestions settings. Each bot has its own memory
  folder and its own workspace (`<worktree_root>/_src/assistant-bots/assistant-<name>`).
- Tasks a bot starts go through the same create path as `/add`, `/code`,
  `/test`; the hub still picks the worker.
- **Bots may message each other** when the roster has two or more; see
  [Messages between bots](#messages-between-bots).
- **Daily budgets** per bot (turns, tokens, tasks started) are optional; see
  [Per-bot daily budgets](#per-bot-daily-budgets).
- Persona and memory apply while `[telegram.agent] enabled = true`, as for the
  single assistant.
- **With a hub**, two configs read the roster. The host whose bot receives
  Telegram updates (often `hub.toml`) needs each bot's `name`,
  `telegram_chats` and `token_env` / `token_file`: it decides which chats it
  serves and polls the own tokens. The host that runs the assistant turns
  (`[hub] assistant_worker`) needs the full entries, including
  `persona_file`, `memory_dir` and `provider`. The simplest is the same
  `[[telegram.bot]]` blocks in both. A worker that takes tasks from chat with
  its own items on needs each bot's `name` and chats too, or the items it
  makes are the default assistant's. Keep Telegram polling on in one of them
  only, as for the shared bot.

#### Escalation rules

Optional, per bot (#676). `escalation` on a `[[telegram.bot]]` entry says
what that bot may do on its own, what needs the owner's approval and what it
must never do. Each key is an action class and each value is `"allow"`,
`"approve"` or `"deny"`:

```toml
[[telegram.bot]]
name = "alpha"
telegram_chats = [111111111]
escalation = { start_task = "allow", open_pr = "approve", push = "deny", settings = "deny" }
```

| Class | Commands the bot proposes |
|-------|---------------------------|
| `start_task` | `/add`, `/code`, `/test`, `/retry`, `/steer` (a follow-up restarts a finished task), `/label` (an intake label starts a task) |
| `open_pr` | `/pr` (push the task branch and open a pull request) |
| `push` | `/brain note` (commit and push to the shared brain repo) |
| `cancel` | `/cancel` |
| `settings` | `/config` edits and `/config pull`, `/providers` edits, `/assistant <provider>`, `/enable`, `/disable`, `/pause`, `/resume`, `/drain`, `/undrain` |

- **`deny`:** atr runs nothing and answers in the bot's chat with the bot, the
  action and the rule (`⛔ Not done: alpha may not start a task (escalation
  rule start_task = deny)`), so the bot or the person can ask the owner.
- **`approve`:** the usual Confirm card, headed with the bot and the rule
  (`🔐 alpha needs the owner's approval to …`). The few classed commands that
  apply at once when run (`/steer`, `/config pull`, `/assistant <provider>`)
  get a card of their own (`alpha proposes: /config pull`) and run only when
  the owner taps it.
- **`allow`:** atr applies the command at once, as if the owner had tapped
  Confirm, and posts the result (`✅ Done without asking (start_task = allow
  for alpha)`). Only where an owner's tap would be accepted from that chat:
  when `[telegram.agent] enabled = true` and `[[telegram.agent.owner]]` is
  set, a Telegram chat that is not an owner's keeps the Confirm card, and so
  does every Slack thread (the reply does not carry who wrote), so a guest
  gets no more done through a bot than by typing. With the agent off or no
  owners listed, `allow` applies in every chat of that bot. On a hub, a task
  command routed to a worker keeps that worker's card (`approve` still heads
  it with the rule).
- **No rule** for a class (and no `escalation` at all) keeps today's
  behaviour exactly. Read-only commands (`/status`, `/tasks`, `/diag` …),
  `/config get`, `/config shared` and `/config lists` have no class and
  always run. Memory commands (`/remember`, `/note`, `/soul`, `/forget`) and
  `/brain pull` are the bot's own and have no class either.
- The rules check what a bot *proposes* (`ATR:` lines), in the same command
  path that builds today's Confirm cards; there is no second queue. A command
  someone types is theirs and is not checked. The default assistant (a chat
  that matches no bot) has no rules.
- The bot is told its rules in its instructions, and `/whoami` lists them.
- An unknown class or value fails the config load with an error that names
  the bot and the accepted values. Merging, opening issues or comments and
  spending have no chat command in atr, so they are not classes yet.

### Messages between bots

With two or more `[[telegram.bot]]` entries a bot can ask another one a
question or hand work over to it (#673). With no roster or one bot nothing
of this exists: no table, no prompt text, no command. The defaults:

```toml
[telegram.bot_messages]
enabled = true       # false = the bots never message each other
max_hops = 4         # longest chain of answers after a thread's first message (1-50)
max_messages = 8     # most messages in one thread, whoever sent them (2-50)
```

- **What a bot writes** in its answer, one line each, at most 3 in one answer:
  `ATR: /ask <bot> <question>`, `ATR: /handoff <bot> <title> | <what is needed
  and what done means>` and `ATR: /reply <message number> <text>`. These are
  the bot's own lines, not chat commands to type: a person writes to a bot in
  that bot's chat.
- **How it arrives.** The message is a row in the state db of the atr process
  that runs the bots: no network hop and no other service. The other bot takes
  it as a normal turn in its own chat, with its own persona, memory, items,
  provider, escalation rules and daily budget. If that chat has a turn queued
  or running, or the bot is over its budget, the message waits and the notify
  tick tries again. A reply goes back to the chat, topic or thread the message
  was written in, as a turn of the bot that asked. A bot gets only what was
  written to it: when beta asks gamma about alpha's question, gamma does not
  see alpha's text.
- **You see it all.** Each message shows in both chats, sent with each bot's
  own token: `✉️ alpha → beta · question #1`, then `✉️ beta → alpha · reply #2
  to #1`. Write in either chat to step in.
- **A handoff** makes an item owned by the recipient (with `[telegram.items]`
  on; without it only the message is sent). It starts no task itself: the
  recipient starts one through `/add`, `/code` or `/test` as for any request,
  with its own Confirm cards or `start_task` rule. So work a bot may not start
  (`start_task = "deny"`) can be handed to one that may.
- **Loop guard.** Messages are threaded by number; a thread has the number of
  its first message. Everything a bot sends while it handles a bot message
  stays in that thread, also when it opens a new question. The message that
  reaches `max_hops` or `max_messages` is the thread's last: it is still
  delivered, the thread stops for good, and both chats get one `🛑 Thread #1
  between assistants reached …` line with it. A raised limit counts for new
  threads only. A thread starts only from a turn no bot message set off, so
  write to a bot to start a new one. The limits cannot be 0.
- **Who can be reached.** Only another bot of the same roster, never the bot
  itself or the default assistant. A bot reads messages in its first
  Telegram chat, else its first Slack entry. With `[telegram.agent] enabled`
  and owners listed, only owners' chats take part on both sides (a Telegram
  chat of an owner, or a Slack DM an owner has written in), so a guest cannot
  reach another bot through theirs.
- A message to a bot that is gone from the config waits until a bot of that
  name is back. Threads and messages stay in the state db (`bot_threads`,
  `bot_messages`; made by the first message, not a schema step).

### Per-bot daily budgets

Optional (#675). Each `[[telegram.bot]]` may cap what it uses in a day. Every
limit is optional and 0 (or absent) means no limit, so a bot without them, the
default assistant and a config without a roster work exactly as before.

```toml
[[telegram.bot]]
name = "alpha"
telegram_chats = [111111111]
daily_turns = 50          # chat turns a day (each assistant run; a provider failover counts each try)
daily_tokens = 2000000    # input + output tokens a day, of its chat turns and of the tasks started from its chats
daily_tasks = 5           # tasks started from its chats a day (/add, /code, /test, a confirmed proposal)
```

- **What counts.** Turns are the assistant runs that ran as the bot. Tokens
  are input plus output (prompt-cache reads and writes are left out, as for
  the per-task `max_tokens`), of those turns and of every run of the tasks
  started from the bot's chats, and only where the provider reports usage: a
  provider that reports none adds nothing. Tasks are the tasks created from
  the bot's chats; such a task records the bot (`tasks.bot`). The numbers are
  summed from the same run and usage rows as `/usage` and the per-task
  kill-switch; there is no separate counter.
- **The day** starts at midnight in the display time zone (`[ui] timezone`,
  else `display_timezone`, else the host's zone), the same day as `/usage`
  and the dashboard. Nothing is reset by hand: at midnight only the new day's
  rows count.
- **At 80%** of a limit the owner gets one alert per bot, limit and day: the
  shared `[telegram]` recipients (`allowed_chat_ids`, the same way as the
  GitHub auth alerts) and the `[slack.alerts]` channel. **At
  100%** one more alert, and the bot refuses with a clear line in its own chat
  (`⛔ alpha has used its daily budget: 50 of 50 chat turns today. It takes
  new chat turns again after midnight (UTC).`). `daily_turns` stops new chat
  turns (messages, watch incidents, suggestions passes, `/diag` follow-ups),
  `daily_tasks` stops new tasks, `daily_tokens` stops both. A turn or task
  that is already running is not stopped (the per-task kill-switch is for
  that), so tokens can end a little over the limit. A follow-up message or
  `/retry` on a task that was already started is not a new task and is not
  refused; cap such a task with the per-task kill-switch (`max_tokens`). A
  watch incident for an over-budget bot gets the plain incident card (no
  assistant turn), and a suggestions pass waits a full interval. If a limit
  is changed during the day, the alerts can come once more for the new value.
- **Where it is counted.** Limits are checked by the process that runs the
  bot's turns and starts its tasks. A `/add` that a hub forwards to a worker
  is created on the worker and is not counted on the hub.
- **Read it:** `dashboard.json` has `roster_budgets` while a roster is set:
  the day, `timezone`, `resets_at` (next midnight, RFC 3339) and, per bot,
  `turns`, `tokens` and `tasks` as `{used, limit, percent, warn}` (`limit` is
  `null` for no limit) plus `stopped` (the limits at 100%).

### Roster page

With at least one `[[telegram.bot]]` the [dashboard](#dashboard) has one more
read-only page, `/roster` (#673), linked as **Assistants** at the top of the
hub dashboard and of this machine's page. No setting of its own: without a
roster it is 404, there is no link, and the other pages are unchanged.

- **One card per bot:** its name, what it used today (against its
  [budget](#per-bot-daily-budgets) when it has one), its chats with when each
  was last active, its open items (those that need you first), its active
  automations and the last tasks started from its chats. At most 8 items,
  automations and tasks are listed, then how many more. The default assistant has no card; its
  items stay in the dashboard's Items box.
- **Messages between assistants** (while [they can message each
  other](#messages-between-bots)): the 30 threads that changed last. Each opens
  on a page of its own, `/roster/thread/<n>`: every message in full with who
  wrote to whom, its type (question, handoff, reply), whether it was delivered,
  and how far the thread is from `max_hops` and `max_messages`, or which limit
  stopped it.
- **On a phone** it is one column with no sideways scroll. Open it in the
  phone's browser and use "Add to Home Screen"; it then opens like an app.
  `/roster` updates in place every 30 seconds from `/roster?fragment=1` while
  the tab is visible (pausing when hidden via `visibilitychange` and refreshing
  once when visible again, with no full page reload); without JavaScript it
  still renders in full with the Refresh link. A thread page does not
  auto-update, so it keeps your place; tap Refresh.
- **Who can read it:** whoever can read the dashboard. It has no login of its
  own, and it answers on the same listeners (`listen`, `[dashboard] bind`) with
  the same `Host` check. It shows chat ids and the full text the bots write to
  each other. Secret values atr knows and token-shaped text are blanked, but a
  bot can write something private that looks like neither, so keep the
  dashboard on your tailnet ([REMOTE-ACCESS.md](REMOTE-ACCESS.md)). `[dashboard] enabled = false` turns it
  off with the rest.
- **Where:** on the process that runs the bots, since it reads that process's
  state db. With the bots in the hub service or in a single process that is
  `/roster` beside its dashboard. With the bots in the worker service of a
  split host it needs `[dashboard] worker_page = true` and answers only on that
  machine, like `/machine`.

### Slack (`[slack]`)

Optional Slack transport for the same atr assistant agent (`[telegram.agent]` / `[telegram.assistant]`) plus a Slack alert sink beside Telegram and `[notify.tincan]`. Off by default (`enabled = false`).

```toml
[slack]
enabled = false
bot_token_env = "ATR_SLACK_BOT_TOKEN"   # xoxb-... bot token (value in shadow.env, never in config.toml)
app_token_env = "ATR_SLACK_APP_TOKEN"   # xapp-... app-level token for Socket Mode (in shadow.env)
allowed_user_ids = []                   # Slack user IDs allowed to DM atr assistant, e.g. ["U01234567"]
events = []                             # empty = all standard task events except opt-in cache_miss; same names & filter as [telegram] events
prefix = "atr:"                         # prefix on Slack alerts
daily_summary = ""                      # optional "HH:MM [TZ]" daily summary to [slack.alerts] channel (unfiltered)
word_commands = false                   # true: a command word in a DM or mention ("dashboard", "drain macbook") runs that command

[slack.alerts]
channel = ""                            # Slack channel ID (e.g. "C01234567") for atr alerts
mode = "all"                            # "all" (default) or "failures" (same semantics as [telegram] alerts)
```

Setup:

1. **Create a Slack app** in your workspace (`api.slack.com/apps` → **Create New App** → *From scratch*).
2. **Enable Socket Mode** (*Settings → Socket Mode* → turn on). Generate an **App-Level Token** with the `connections:write` scope (`xapp-...`). Socket Mode uses an outbound WebSocket, so no inbound public URL or webhook is required (works behind a tailnet).
3. **Bot Token Scopes** (*Features → OAuth & Permissions → Bot Token Scopes*):
   - `chat:write` — post DM replies, Confirm cards, and channel alerts
   - `im:history` — receive incoming DM messages
   - `im:read` — read DM metadata
   - `im:write` — open/reply in DMs
   - `app_mentions:read` — optional: receive @mentions in channels (thread sessions, below)
   - `channels:read`, `groups:read` — with mentions: when Slack leaves `channel_type` out of a mention, atr asks `conversations.info` whether it is a channel; if it cannot tell (no scope, a group DM), the mention is ignored
4. **Event Subscriptions** (*Features → Event Subscriptions* → turn on): under *Subscribe to bot events*, add `message.im` (and `app_mention` for channel @mentions).
5. **Interactivity & Shortcuts** (*Features → Interactivity & Shortcuts* → turn on) so Block Kit **Confirm / Cancel** buttons deliver `block_actions` over Socket Mode.
6. **App Home** (*Features → App Home*): enable *Messages Tab* and *Allow users to send Slash commands and messages from the messages tab* so you can DM the bot.
7. **Install the app** to your workspace, copy the **Bot User OAuth Token** (`xoxb-...`), and invite the bot to your alerts channel (`/invite @<bot name>`) if using `[slack.alerts] channel`.
8. **Store tokens on the host only** in `~/.config/atr/shadow.env` (mode `0600`), never in `config.toml`, chat, git, or logs:
   ```sh
   ATR_SLACK_BOT_TOKEN=xoxb-...
   ATR_SLACK_APP_TOKEN=xapp-...
   ```
   Putting `bot_token`, `app_token`, or `token` in `config.toml` is a hard load error.
9. **Allow-list your Slack user ID** (profile → *Copy member ID*, e.g. `U01234567`) in `[slack] allowed_user_ids`. Allow-listed users are served in direct messages (`channel_type = "im"`) and, when they @mention the bot, in channels (#400); non-listed users, plain channel messages without a mention, group DMs (`mpim`), and bot messages are ignored.
10. **Verify with `atr doctor`**: shows a `slack` line reporting token presence, API reachability (`auth.test`), allow-list count, alerts channel, and what the running service sees (`socket ok`, or `service ok` in alerts-only mode), without printing either token.

Go live on a running host (one host only, normally the hub):

```sh
# 1. tokens: add ATR_SLACK_BOT_TOKEN and ATR_SLACK_APP_TOKEN to ~/.config/atr/shadow.env (mode 0600)
# 2. config
atr config set slack.allowed_user_ids '["U01234567"]'
atr config set slack.alerts.channel C01234567
atr config set slack.enabled true
# 3. tokens, alerts channel and Socket Mode, straight from shadow.env
atr slack test
# 4. the service reads shadow.env only when it starts
atr service restart
# 5. what the running service sees
atr doctor
```

`atr slack test` calls `auth.test` with the bot token, posts one test message to `[slack.alerts] channel` (`atr: test alert from `atr slack test` on <host>…`), and, when `allowed_user_ids` is set, checks the app-level token with `apps.connections.open`. It prints one `ok` / `FAIL` line per step with a `fix:` line for the usual errors (`not_in_channel`: invite the bot to the channel; `channel_not_found`: use the channel ID; `not_allowed_token_type`: the two tokens are swapped), and exits 1 on any failure. It reads the tokens from the shell or `shadow.env`, so it works before the restart and before `enabled = true`. It never prints a token.

`atr serve` gets the tokens from its environment, which `atr-serve.sh` fills from `shadow.env` once, at start. Host-local environment that is not a secret and not atr's (`JAVA_HOME`, `ADB_LIBUSB`, `TINCAN_CONFIG`, an extra `PATH` for maestro, …) goes in `~/.config/atr/serve-env.sh`, which the launcher sources after `shadow.env` when it exists, with `set -a` like `shadow.env`, so plain `KEY=value` lines are exported to `atr serve`. `atr service install` and `atr upgrade` rewrite `atr-serve.sh` from the template, so lines added to it by hand are lost; a rewrite of a launcher that differs keeps it as `atr-serve.sh.bak` and logs `replacing the service launcher`. `atr config set` reloads the config but not the environment, so **a token added to `shadow.env` needs `atr service restart`**. Until then the `slack` doctor line is not `ok`:

```text
FAIL  slack   ATR_SLACK_BOT_TOKEN in shadow.env, ATR_SLACK_APP_TOKEN in shadow.env, reachable (Acme/atrbot), allow-list=1 user(s), alerts=C01234567, service: ATR_SLACK_APP_TOKEN is not set in the atr serve environment; restart atr serve after editing shadow.env
warn  slack   …, service: no Slack state recorded by atr serve yet
ok    slack   …, alerts=C01234567, socket ok
```

The `service:` part comes from `slack-health.json`, which `atr serve` writes (the same state as `slack_health` in `/status`). `socket ok` means the service completed a Socket Mode handshake. `service ok` is the alerts-only form (no `allowed_user_ids`, so no socket): the service has the bot token.

After `ok`, check in Slack itself: a DM from an allow-listed user gets a reply, a DM from anyone else gets none, a side-effect command such as `/pause` shows Confirm / Cancel first, and one real task alert reaches the channel.

Behaviour:
- **Same agent:** Slack DMs talk to the same `[telegram.agent]` / `[telegram.assistant]` persona, host-local memory (`MEMORY.md`, `log/`), and `context_files` (session key `sl_<channel>`).
- **Channel @mentions and threads (#400):** only in the channels listed in `[slack] mention_channels = ["C0123…"]` (default empty: no channel; team channels are opt-in one by one), an allow-listed user who @mentions the bot in a channel (the bot must be in it) starts or continues a session for that thread: key `sl_<channel>_t<thread ts>` (`.` written as `-`), one per thread, and every reply, Confirm card and diagnosis line goes into the thread. A mention inside a thread continues that thread's session; a plain channel message without a mention is ignored, and so is a mention in a group DM (`mpim`) or a DM. Confirm buttons work in the thread (still allow-listed users only). A provider pin set in a thread (`/assistant <name>`, the picker) applies to that thread only. A task started from a thread (`/add`, `/code`, `/test` after Confirm) stores `output_spec = "<channel>/<thread ts>"`, so its reply goes back into that thread (from a DM, to the DM). With `[telegram] report_back = true` (default off) a failure or needs-attention line goes there too, and a check-only task started from chat (`/test <repo> <prompt>`, `/add --check-only`) answers there as well. All chat features are optional: [OPTIONAL-FEATURES.md](OPTIONAL-FEATURES.md).
- **One person across Telegram and Slack (#400):** list the owner once with both ids, and the assistant knows who it is talking to wherever they write (`## Who you are talking to` in each turn; same persona, memory and shared brain; separate sessions per chat and thread):
  ```toml
  [[telegram.agent.owner]]
  name = "the owner"
  telegram = 123456789        # Telegram chat id (private chat = user id); 0 = none
  slack = "U01234567"         # Slack member id; empty = none
  ```
  With at least one owner listed and the agent on, only an owner may start or steer a task from chat (`only an owner ([[telegram.agent.owner]]) can start tasks from chat`) and only an owner may press Confirm or Cancel on a card (also `/label`, `/test <repo> #N`, `/cancel`, `/retry`), reset the chat (`/new`, **New chat**), change its provider (`/assistant`, the picker) or interrupt or cancel a run from its buttons; a guest's press leaves the card and its pending action as they were and the refusal goes only to that person (Slack `chat.postEphemeral`). Other allow-listed users can still ask and read. With no owner listed nothing changes.
- **Same Confirm gates:** Every side-effect command (`/add`, `/code`, `/test`, `/label`, `/remember`, `/forget`, `/retry`, `/cancel`, `/pause`, `/resume`, `/approve`, `/pr`, `/enable`, `/disable`, `/config set`, `/providers ...`, `/worker`, `/hub`) posts Block Kit **Confirm / Cancel** buttons and does nothing until the owner confirms. Stale or cancelled confirms expire like Telegram's (or on restart).
- **Alerts:** One event is one message to `[slack.alerts] channel`. Task-lifecycle events use the same `[slack] events` and `[slack.alerts] mode` filters as Telegram; token-expiry, health, selfcheck, runner-lock, and daily summary stay unfiltered. Delivery runs on a background worker and never blocks or fails a task run.
- **Redaction:** Outbound Slack text, doctor output, health state (`slack-health.json`), logs, and `status` JSON redact Slack tokens (`xoxb-`, `xapp-`, `xoxp-`, …), GitHub tokens, `sk-` keys, Telegram tokens, `Bearer` headers, and `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=` assignments.

### Repos

**One repo** — top-level shorthand (what `atr init` writes):

```toml
repo_path = "~/src/my-repo"
task_key_prefix = "task"
[github]
enabled = true
repo = "owner/my-repo"
label = "for:atr"
```

**Several repos** — repeatable `[[repo]]` blocks. Task keys are `{name}-{issue}`.

```toml
[github]
enabled = true

[[repo]]
name = "demo-1"
path = "~/src/demo-1"
github = "owner/demo-1"
label = "for:atr"

[[repo]]
name = "website"
path = "~/src/website"
github = "owner/website"
label = "for:atr"
```

`label` (here and in `[github]`) may be a comma-separated list meaning any of
them: `label = "for:atr,for:agnt"`. An issue with several of them is one task.
A `[[repo]]` with no `label` inherits `[github] label`; if both are empty it uses
`for:atr`. A repo's own non-empty `label` wins.

Optional per-repo: `branch_prefix`, `base`, `system_prompt_file`, `max_parallel`,
`lessons` (`true`/`false`, overrides `[lessons] enabled` for that repo),
`notify_agent` (hub mode only: the Tincan agent that gets the end-wake for
issues of this repo; empty = `[hub] notify_agent`), `owner` (the Tincan agent
a `needs_attention` task or per-PR watch hand-back/quiet ping of this repo goes
to; empty = off, see [Tincan task pings](#tincan-task-pings-notifytincan)),
`pr_watch` (`true`/`false`, hub mode only: opt this repo into or out of
[per-PR watch](HUB.md#per-pr-watch); omitted = follow `[hub] pr_watch`).

```bash
atr repos list
atr repos add owner/website --path ~/src/website
atr repos enable website
atr config migrate
```

### GitHub intake output

A labelled GitHub issue becomes a git-workspace task. What a green run
delivers depends on the issue's labels:

```toml
[github]
# Labels that mark coding work. [hub] coding_labels and
# [hub] coding_class_label count too. Default ["atr:code"].
coding_labels = ["atr:code"]
# What a coding issue delivers: "pr" (default), "branch", or "reply".
coding_output = "pr"

# Optional per label, wins over the class: "pr", "branch", or "reply".
[labels."needs:pr"]
output = "pr"
```

Order: a lane-scoped proof task (`atr:<worker>:ios|android`) always gets
`reply`; else the first `[labels.<name>] output` on the issue; else a proof
label (`[hub] proof_labels` / `proof_class_label`) gives `reply`; else a coding
label gives `coding_output`; else `reply` (as before). With `pr` on a plain
issue atr commits, pushes the task branch, and opens the pull request
(`Fixes #<issue>`); with `branch` it commits and pushes only. When a coding
label is placed on an **existing pull request** with `pr` or `branch` output
(#512), atr targets that pull request's head branch (fast-forward push only,
rebasing on a clean move, never force-pushing, never opening a duplicate PR;
fork PRs and protected head branches are reported clearly) and always posts an
`atr code (` comment on the pull request with a `VERDICT:` line (proven, not
proven, or push refused). `reply` posts nothing on its own for a
GitHub source, so a coding run with `reply` stays `waiting` (idle) with its diff
in the worktree. The worker shows what is left there as `tasks[].undelivered`
in `/status`, and a hub reads a coding lane with such a task as failed (`passed
with nothing delivered`, see [HUB.md](HUB.md#outcomes)). Any other value in
`coding_output` or `output` is a config error.

The output is decided once, when the task is created. A later comment on the
issue is a follow-up and never changes it (#299); neither does a plain
`atr add --key <key> "more"`. Only an output that is named changes it:
`atr add --key <key> --output pr "..."`, or `atr repair output <key>` (#301),
which also queues the turn that delivers the work.

A `pr` or `branch` task is delivered before it rests. After a green run atr
commits, pushes and opens the pull request, and then looks at the worktree:
the task is `waiting` only when a pushed commit or a pull request exists for
its branch and no file is left uncommitted. Otherwise it ends
`needs_attention`, its result starts with `passed with nothing delivered:` and
what is missing (`3 uncommitted files in the worktree`, `1 unpushed commit and
no pull request`, `no commit past main and no pull request`), and its worktree
is kept. Shadow, check-only and compare tasks are not checked.

### Lessons

Per-repo notes from earlier runs, injected into the per-task part of the
prompt (never the cached prefix) on a task's **first** run only. Resumed
sessions already have them. Plan, review and Telegram assistant runs never get
them. Off by default.

```toml
[lessons]
enabled = false      # all repos; or `lessons = true` in one [[repo]]
max_entries = 20     # stored per repo; oldest unpinned (by last use) pruned first
max_bytes = "4k"     # cap on the injected "## Repo lessons (atr)" block
provider = ""        # reflect provider; empty = the driver
ttl = "30d"          # unpinned lessons not created or injected within this are dropped
on = ["task_timeout","run_timeout","stalled","verify_failed","verify_retry_passed",
      "tests_modified","needs_attention","review_request_changes"]
```

**Automatic reflection.** When a task in a repo with lessons on ends with one
of the `on` signals (verify failed, tests modified, stalled, needs attention,
past `task_timeout`, or a success that needed a verify retry or a review
round), atr runs one short reflection: a read-only run on `[lessons] provider`
(or the driver) in an empty directory, capped at 3 turns (Grok/Claude get
`--max-turns 3`, plan permission mode and a JSON schema). It sees the task
record (request, summary, commands, failing checks, diff, all size-capped) and
the repo's existing lessons, and returns at most 2 lessons of up to 240
characters. Each is scrubbed, then either stored with evidence from atr's own
records (task key, run id, signal) or, if it is a near-duplicate (word
overlap ≥ 0.6) of an existing lesson, counted as a hit on that one. A clean
first-try success, quota/auth failures and cancels never reflect. The
reflection runs in the background under a hidden task `<key>-reflect` (in
usage and quotas, not in task lists); it never changes the task's status, and
it is skipped when the provider is disabled, cooling down or over quota.
Point `provider` at a cheap or local model to make it nearly free. `ttl` is
applied when lessons are injected, on each reflection and by `atr gc`.

Lessons live in the state DB (`lessons` table), not in the repo, so they never
show up in diffs. Manage them with `atr lessons list|add|pin|unpin|clear|export`
([USAGE.md](USAGE.md#repo-lessons)). Each run records which lesson ids it got.
Lessons only apply to tasks in a configured repo (`[[repo]]`, or the
`repo_path` shorthand, whose name is `task_key_prefix`).

### Swarm awareness

Same repo, same host. Off by default. While two or more git tasks run, atr
records file paths each task reads from the provider stream (tool-use events).
When another running task's worktree changes a path this task already read
(diff against the common base, at turn boundaries and on a short timer, not
per write), atr queues one note: path, which task changed it, a one-line diff
stat, and the command to see the diff. The note waits for the next turn on the
same queue as `steer_task`. It never interrupts a live turn. One note per
(file, task) pair, and at most `max_notes` per task inside `rate_limit`.

A running task can message one running task on the same repo, or all of them.
Same queue, same owner-only MCP and CLI access as `steer_task`. Both tasks log
the message. A key that is not running, or not on that repo, is refused.

Providers whose stream has no file-read events (codex, cursor, and any other
kind, or claude/grok/agy/opencode when `--output-format` is not a JSON
stream) are `unsupported`: atr records that on the run and does not track
their reads. `atr doctor` prints one line (`disabled`, or `enabled` with which
providers are supported). Cross-host hub delivery is not in this switch. This
does not change one-writer-per-branch.

```toml
[swarm_awareness]
enabled = false           # default
opt_out_label = "atr:no-swarm"  # a task with this label is left out
check_interval = "15s"
rate_limit = "5m"
max_notes = 5
```

```bash
atr message <task-key> --body "look at src/lib.rs"   # from inside a run, sender is $ATR_TASK_KEY
atr message --all --body "rebasing on main"
```

MCP tool `message_task` takes `from`, `message`, and either `to` or `broadcast`.

### CLI versions

atr does not pin CLI versions. `atr doctor` shows `ok cli <name> <path>
<version>`. An old `[[provider]] expected_version` key is still accepted but
ignored (doctor prints a one-line note); delete it.

### Transient retries

```toml
[retry]
enabled = true
max_attempts = 4
backoff = ["1m", "2m", "4m", "8m"]
```

After a run that looks like it will clear on its own (provider overloaded /
at capacity, HTTP 429 without a parsed quota reset, 5xx, HTTP 408 / request
timeout, connection reset/timeout/dropped stream), atr keeps the task `queued`
and waits the next backoff step. Attempt count and `retry_next_at` are stored on the task so a
`serve` restart keeps the schedule. When the provider still has a session and
supports resume, the next try sends a short “continue where you left off”
prompt; otherwise the last prompt is rerun on a new session.

Lasting failures are not retried here: auth / signed out, invalid arguments,
quota with a reset already parsed by `[quota]` / `quota.rs`, and task-logic
failures (`needs_attention`, tests failed, …). Stall resumes stay on
`[[provider]].health.stall_resumes`. `atr retry <key>` (or a new message)
clears the schedule and starts again.

`max_attempts` is retries after the first failure (4 → waits of 1, 2, 4, then
8 minutes). `enabled = false` turns this off.

### Heartbeat and stalls

```toml
# Optional extra directories whose recent file writes count as heartbeat
# liveness (e.g. detached proof/test evidence written outside the worktree).
# Precedence: task > [labels.<name>] > global. Empty by default.
# liveness_paths = ["~/app-qa"]

[[provider]]
name = "grok"
kind = "grok"
heartbeat_timeout = "10m"     # default; also accepted as [provider.health]
# [provider.health]
# heartbeat_timeout = "10m"
# startup_timeout = "90s"
# stall_resumes = 1
# unhealthy_cooldown = "10m"
```

After the CLI has produced output, atr treats a quiet stdout as a stall only
when all of the following are idle:

- the CLI process tree (no CPU/IO growth on the CLI or its descendants);
- the task worktree (no file writes newer than the last event/check, skipping
  `.git/` and `.atr/`);
- configured `liveness_paths` (no file writes newer than the last event/check,
  bounded walk up to depth 8 and 4,000 entries per path, symlinks skipped);
- any pending Claude Code `ScheduleWakeup` wait window.

A long-running child the agent started (test driver, build) keeps the run
alive, and detached runners that write evidence outside the worktree keep it
alive when their output directory is listed in `liveness_paths`. Set
`liveness_paths` globally, per label in `[labels.<name>]`, or per task via
`--liveness-path` (repeatable on `atr add` / `atr submit`) or HTTP/MCP
`liveness_paths` (precedence: **task > label > global**; an explicit empty
list overrides inherited paths).

For `kind = "claude"` providers, when the CLI's last tool event is
`ScheduleWakeup` with a positive delay (`delaySeconds`), atr treats silence as
live until `wake_time + 2m` grace, capped at `run_timeout`. The pending wakeup
clears as soon as another tool runs, the `ScheduleWakeup` tool call errors,
`stop = true` is sent, or a new user turn arrives. Startup timeout (silence
before the first output) is unchanged.

There is no per-task heartbeat override; set it on the provider. A stall retry
of the same session reuses the worktree as-is (no checkout/reset) while that
task still owns the pool slot. A new task never checks out a slot a live task
owns; it takes another slot or waits. When it does land on a free slot, it
prepares the tree.

### Per-task kill-switch

A hard per-task limit on spend and loops (#665). Every key is optional and
off when no level sets it: a config without them behaves as before. `0` means
"not set at this level", not "no limit": a task or label `0` inherits the
label or provider value. They are
per task, not per run: `max_tokens`, `max_cost_usd` and `max_turns_total` sum
every run of the task since its wall clock last started (the same window as
`task_timeout`: `atr retry` or a new message on a finished task starts it
again), resumes and provider failovers included.

| Key | Stops the task when |
|-----|---------------------|
| `max_tokens` | input + output tokens reach N (prompt-cache reads and writes do not count; the same tokens as a `[[provider.quota]]` window with `unit = "tokens"`) |
| `max_cost_usd` | the cost the CLI reports reaches this many USD (a subscription CLI that reports no cost never trips it) |
| `max_turns_total` | agent turns reach N (the highest `num_turns` a run reports, else one per turn event: a codex `turn.completed`, an opencode `step_finish`, an agy finished step, or an agy plain JSON result's `num_turns` when it has no step; a run that used tokens but reported no turns counts as one; a Grok Build run counts as the whole `--max-turns` it was given, see below) |
| `max_repeated_failures` | the same failure ends N runs in a row (`verify_failed` included), or a resume of the same session fails the same way with no change to the work tree (HEAD, diff, and the size and time of untracked files) |

Precedence is **task > label > provider**, key by key, like the cap fields
above:

```toml
[[provider]]
name = "claude"
kind = "claude"
max_tokens = 2000000          # default for every task on this provider
max_repeated_failures = 3

[labels.proof]
max_cost_usd = 5.0            # wins over a provider default for tasks with this label
max_turns_total = 200
```

Per task: `atr add` / `atr submit` `--max-tokens N`, `--max-cost-usd USD`,
`--max-turns-total N`, `--max-repeated-failures N`, or the same keys in the
HTTP `POST /tasks` / `POST /tasks/<key>/messages` body and the MCP
`add_task` arguments. A follow-up message sets the keys it names and keeps
the task's others; a `0` or missing key leaves the task's value as it is
(there is no way to unset a task-level limit, only to raise it).

**Raising a limit.** For a task-level limit, send a follow-up with a higher
value (`atr submit <key> --max-tokens N "..."` or the same key on
`POST /tasks/<key>/messages`): the follow-up starts a new window and queues
the task, so no retry is needed. For a label or provider limit, change the
config, then `atr retry <key>`. History cleanup (`run_retention`,
`atr gc --history-older-than`) keeps the runs of a task's current window
while the task can still start, so the totals survive it.

**Enforcement.** A CLI that streams usage events while it runs is stopped
when the task total reaches a limit: unless it ends by itself within
`kill_grace` (at most 2 seconds), atr ends its process group like the run cap
(`SIGTERM`, `kill_grace`, then `SIGKILL`) and stops what it left behind, also
when the CLI closed its output but kept running. A
limit crossed by the run's own final result (a `type: result` line, agy's
`result`) never kills it: the run ends, delivered work is settled as usual,
and the next start is refused. Usage a CLI reports only at
the end of a run (Grok Build's `grok usage`, a plain JSON result) is checked
after the run and before any resume, retry or failover, and the next start
is refused. As a second line of defence, a `--max-turns` the run already
passes (a plan or review run, `args`) is lowered to the turns the task has
left, and a Grok Build run (which always gets one) gets at most that many; no
other budget flag is added (atr does not rely on one). Grok Build reports no
turn count, so under `max_turns_total` each Grok run counts as the whole
`--max-turns` it was given, from the moment it starts (a run cut short by a
shutdown or a cancel still counts; a CLI that fails to spawn gets the charge
back), whether it used them all or not: Grok runs summed
over the task never get more model turns than `max_turns_total`, and a task
can stop before it used them all. A
spend that cannot be read, or a Grok turn charge that cannot be stored (a
database error), before a start or as the run is readied, fails closed: the run is not started and the task ends
`budget_exceeded`, like any other kill-switch stop. A failure signature is the run outcome plus the
first line of its message (else the last stderr line) with numbers and long
hex ids blanked; delivered work (`success`, `checked`), a proof lane's verdict
(`proof_flaky`, `proof_failed`, `not_proven`), `limit`, `auth` and
cancels never count. A run that delivered is settled as usual even past a
limit: the limit then refuses the next start. The built-in `[review]` run is
a start too, under the worker's limits (task, label, the worker's
`[[provider]]`, then any key only the review driver's `[[provider]]` sets):
with the budget used up, or a spend that cannot be read, it is skipped (the
worker's result stands); otherwise it runs under the same mid-run stop and
turn cap. Its tokens and turns are always stored and count toward the task's
totals. The subtasks a plan creates inherit the planning task's own limits,
key by key, unless a subtask sets that key itself; each subtask has its own
totals.

**What you see.** The task ends `failed`; the run (or a marker run, when no
start was allowed) has outcome `budget_exceeded` or `loop_detected`, distinct
from `run_timeout`, `stalled` and a usage-limit cooldown, with an event of the
same name. Nothing resumes, retries or overflows it. The task result, the
comment on its pull request (or its reply / issue comment) and the `failed`
notification name the limit, the value reached and the provider, for example
`budget_exceeded: max_tokens = 2000000 reached (2001234 tokens) on provider
claude`. Chat and TUI sessions are never stopped by it. `0` means "not set",
so a task flag can raise a task's own limit but not clear it; clear a label
or provider default in the config.

### Run wall-clock cap

`[[provider]] run_timeout` (default `90m`) is a cap on one CLI process, not a
hang. Hitting it is outcome `run_timeout`, skip reason `wall_clock_cap`, and
Telegram `cap_reached` — never `stalled` / CLI hang / heartbeat, and never a
usage `limit`. Same-session resumes still use `stall_resumes` (default 1).
Exhausting them does not cool the provider.

A task that pinned a provider (`--provider`, `provider:` label, `--model`, or
a compare-arm strict pin) does **not** overflow to another provider when the
cap is exhausted; the task goes to `needs_attention` unless you allow
overflow. A strict pin (`--model` or a compare-arm strict pin) never
overflows on cap, even with `overflow_on_cap = true`. Unpinned tasks still
overflow. Real usage-limit overflow is unchanged.

Precedence for the cap, resume budget, and overflow flag: **task > label >
global / provider default**, so a label's `overflow_on_cap` wins over the
top-level flag.

```toml
# omit = overflow on cap only when the task did not pin a provider
# overflow_on_cap = false   # never overflow on cap
# overflow_on_cap = true    # always overflow on cap (strict pins still never)

[labels.proof]
run_timeout = "3h"
stall_resumes = 4
# liveness_paths = ["~/app-qa"]
# overflow_on_cap = false
# notify_agent = "app-team"   # [notify.tincan] owner for this label

# Optional class list. Empty or missing = today's global [[provider]] order.
# providers = ["claude", "grok"]   # ordered; names must be a [[provider]]
# strict = false                    # true: never leave this list (needs a non-empty providers)
# priority = 0                      # lower starts first; unset counts as 0
# output = "pr"                     # GitHub intake output: pr, branch, or reply (see GitHub intake output)
```

A class is nothing but a label on the task (`atr add --labels`, a GitHub
issue label, HTTP/MCP `labels`). Nothing else is inferred. The first matching
label fills each unset field, same as the cap fields above. `strict = true`
with an empty `providers` list is a config error, and so is a name that is
not a `[[provider]]`. See
[Choosing the driver provider and model](#choosing-the-driver-provider-and-model)
for the pick order and the `atr:test` / `atr:code` example.

CLI / HTTP / MCP (task wins over `[labels.<name>]`):

```bash
atr add --provider claude --labels proof --run-timeout 3h --stall-resumes 4 \
  --repo ~/src/my-repo "prove iOS+Android"
```

`--overflow-on-cap false` stores a per-task override. Label names match
`tasks.labels` (GitHub issue labels, `--labels`, HTTP/MCP `labels`)
case-insensitively.

`--labels proof` on a repo that is not in `[proof] app_repos` is this timeout
and class label. It does not start the Dev Client proof scope. That scope
applies when the repo is in `[proof] app_repos` and the labels include
`proof` and/or `atr:test` (or `[hub] proof_class_label`) and not `atr:code`.
See [Proof scope](HOW-IT-WORKS.md#proof-scope). The touched-flow list is
`atr add --loop-flows customer.smoke,provider.smoke` or a brief line
`loop-flows: customer.smoke,provider.smoke`. The map is the repo's own
`.atr/proof-scope.toml` or `qa/e2e/proof-scope.toml`, else `[proof]
scope_file`, else the built-in example `config/proof-scope.toml`.

The scope map (not `config.toml`) has two optional keys for a cheaper
standard proof (#657). Both are unset in the built-in example, which keeps
the whole suite for both:

```toml
# proof-scope.toml
first_pass = ["customer.smoke", "provider.smoke"]           # first pass of a standard proof; empty = the whole suite
fallback_loop_flows = ["customer.smoke", "provider.smoke"]  # loops of a diff that maps to no flow; empty = the whole suite
```

With `first_pass` set, the `## Proof scope` block lists those flows as the
first pass and the verdict needs only them and the looped flows. A
`proof-scope: full` brief line or a `proof-scope:full` label still asks for
the whole suite. `fallback_loop_flows` replaces only the `(no mapping hit)`
fallback; its note keeps the old text and adds the list. Ids outside `suite`
are logged and dropped. The map's `repos` list is matched like `app_repos`
below; an `owner/name` entry there matches only that GitHub slug. See [Proof scope](HOW-IT-WORKS.md#proof-scope).

```toml
[proof]
app_repos = []          # repo names, any case: the checkout folder name, or the GitHub slug or name of the [[repo]] at that path; empty = none (doctor warns when proof lanes are set up)
standing_approval = ""  # text added to the pre-authorized block of a proof lane on such a repo
scope_file = ""         # proof scope map used when the repo has none of its own; empty = built-in example
simulator_idle_shutdown_minutes = 20  # shut down the iOS simulators atr booted after this many minutes with no iOS lane; 0 = never
emulator_idle_shutdown_minutes = 20   # stop the Android emulators atr started after this many minutes with no Android lane; 0 = never
loop_count_fast = 0          # loops when one loop takes loop_minutes_threshold minutes or less; 0 = the scope file's loop_count (default 5)
loop_count_slow = 3          # loops when one loop takes longer
loop_minutes_threshold = 10  # 0 = always loop_count_fast (the count before #504)

# One table per app repo, named like app_repos. Every key is off when unset.
[proof.repo.app-repo]
config_only_globs = []       # config or startup paths; a diff of only these loops config_only_loop_flows
config_only_loop_flows = []  # the smoke subset for such a diff, e.g. ["customer.smoke"]
carry_over = false           # a retry on the same head and Dev Client build skips flow runs that passed
preflight = false            # check the host before a proof lane starts
env_file = ""                # the env file the lane needs: absolute, or relative to the repo checkout
ios_bundle_id = ""           # the Dev Client's iOS bundle id (preflight, carry_over)
android_package = ""         # the Dev Client's Android package (preflight, carry_over)
e2e_dir = ""                 # E2E package preflight installs from its lockfile; relative to the worktree
```

### Loop count by cost (`[proof] loop_count_*`)

On by default. One full pass of the suite comes first, then the loops of the
selected flows: `loop_count_fast` loops (default: the scope file's
`loop_count`, 5) when one loop takes `loop_minutes_threshold` minutes or less
(default 10), else `loop_count_slow` (default 3). atr does not run the flows
itself, so the rule goes into the lane's `## Proof scope` block: the agent
takes the time of one loop from what those flows took in the full pass or
from loop1, decides before loop2, keeps the count, and says
`LOOPS: N (one loop M min)` in its final message. PASS is N/N for the N it
chose. The CLI also gets `ATR_LOOP_COUNT_FAST`, `ATR_LOOP_COUNT_SLOW` and
`ATR_LOOP_MINUTES` for a driver script. `loop_minutes_threshold = 0`, or a
slow count not below the fast one, is a fixed count and the prompt reads as
before. A retry that carries credit over (below) keeps the count of the run
it carries from.

### Per app repo (`[proof.repo.<name>]`)

The name is matched like `app_repos`: the checkout folder name, or the
GitHub slug or name of the `[[repo]]` at that path, any case. A table for a
repo outside `app_repos` only has `preflight`; `atr doctor` warns about keys
that cannot work there (`proof repos`).

**Config-only diffs.** With `config_only_globs` and `config_only_loop_flows`
both set, a pull request whose every changed path matches one of the globs,
and no flow rule of the scope map, loops only the smoke subset after the
full pass. Use it for app entry, API and environment config: paths that touch
no screen and no flow file. The note is `loop-flows config-only diff: smoke
subset <flows>`. A path that also matches a flow rule is not config-only, so
the flow wins. An explicit `--loop-flows` or a `loop-flows:` brief line still
wins over the diff. A subset that names a flow outside the suite is ignored
(logged) and the usual derivation runs. Globs work like the scope map's:
case-insensitive, `*` does not cross `/`, `**` does.

```toml
[proof.repo.app-repo]
config_only_globs = ["mobile/App.js", "mobile/app.config.*", "mobile/src/config/**", "**/.env*"]
config_only_loop_flows = ["customer.smoke"]
```

**Credit carry-over.** With `carry_over = true` (and the Dev Client id for the
lane's platform, `ios_bundle_id` / `android_package`), the agent appends one
line per flow run to `$ATR_PROOF_CREDIT_FILE` (`PASS full customer.smoke`,
`FAIL loop2 provider.smoke`, and `LOOPS <N> <minutes>`). When the run ends,
whatever its outcome (a stall and a failure included), atr keeps the flow
runs that passed in the state db for that repo and lane, with the head commit
and the Dev Client build they ran on. The next run on the same head and build
(a resume, a retry, or a new task such as `<key>-r2`) is told which flow runs
already passed and runs only the failed and unrun ones. A new head commit or
a new Dev Client build drops all credit, and so does a `PASS` verdict.

- The build is read from the host, not from the agent: on iOS the installed
  app's bundle path and time on the booted simulator (`simctl
  get_app_container`), on Android `versionCode` and `lastUpdateTime` from
  `adb shell dumpsys package`. A reinstall is a new build. It is read at the
  start and at the end of the run: a build that changed during the run drops
  the credit, and one that cannot be read at the end adds nothing.
- No Dev Client id, no booted device, or no head commit: that run carries
  nothing and records nothing.
- The task that carried credit over shows it on `/status` as
  `tasks[].proof_credit` (`3 flow runs carried over from run 41
  (app-repo-12-ios)`), also added to `verdict_line`.
- A flow run that failed is not carried: the retry runs it again, and its
  result there counts.

**Host preflight.** With `preflight = true`, before a proof lane on that repo
starts, atr checks in this order: a booted iOS simulator (iOS lane, also a
proof lane with no platform) or an Android emulator or device that is up
(`adb devices`, Android lane); the `env_file`, when set; the Dev Client
(`ios_bundle_id` / `android_package`, when set) installed on that device. The
first check that fails stops the lane before a worktree or a run exists: the
task goes to `needs_attention` with one reason, for example `PREFLIGHT FAILED
app-repo-12-ios on host-a: simulator: no iOS simulator is booted. The lane
was not started.` Fix the host and retry the task. `ATR_SIMCTL=off` /
`ATR_ADB=off` make the device checks fail on that host. With preflight on,
keep a simulator booted: the idle shutdown only stops the ones atr booted.

On an Android lane, preflight also sets `font_scale` back to `1.0` on every
Android emulator or device that is up, a plugged-in phone included, (`adb shell settings put system
font_scale 1.0`) and reads it back: a larger scale left by an earlier task
pushes dialogs and menu items under the navigation bar. When the reset fails
or does not read back as 1.0, the check is `font scale`.

With `e2e_dir` set (the folder of the E2E package, for example `qa/e2e`),
preflight installs that package's dependencies once the worktree exists and
before the agent starts, when `node_modules` is missing or was installed
from other lockfiles.

- The folder must be inside the task's worktree: an absolute path, `~` or
  `..` fails the check (and `atr doctor` warns), and so does a folder that
  resolves outside the worktree through a symlink.
- The first lockfile found, in this order, picks the install:
  `npm-shrinkwrap.json` or `package-lock.json` (`npm ci`), `pnpm-lock.yaml`
  (`pnpm install --frozen-lockfile`), `yarn.lock` (`yarn install
  --frozen-lockfile`, or `--immutable` for a Yarn 2+ lockfile), `bun.lock` /
  `bun.lockb` (`bun install --frozen-lockfile`).
- The install runs the package's lifecycle scripts as the atr user, with a
  15 minute timeout. Its environment is cut down to `PATH`, `HOME`, locale,
  temp and proxy variables, the package manager's own (`npm_config_*`,
  `NODE_*`, `COREPACK_*`, `PNPM_*`, `YARN_*`, `BUN_*`, node version
  managers), `NPM_TOKEN` and `NODE_AUTH_TOKEN`, plus `CI=1`. devDependencies
  are always installed: `NODE_ENV=development`, `npm_config_include=dev` and
  `YARN_PRODUCTION=false` are set, and `npm_config_production`, `_omit` and
  `_only` of the atr process are dropped. GitHub and bot
  tokens are not passed to those scripts. `HOME` is a fresh private folder
  (removed afterwards) holding only copies of `~/.npmrc`, `~/.yarnrc` and
  `~/.yarnrc.yml`, with `TMPDIR` inside it and the npm cache still in
  `~/.npm`, so the operator's `~/.config` (gh login, atr's env files) is not
  under `$HOME`. This is not a sandbox: the scripts run as the atr user.
  Install output kept in the reason has tokens, URL credentials and npm
  `_authToken` / `_auth` / `_password` values redacted.
- atr notes a hash of every lockfile there and `package.json` in
  `node_modules/.atr-lockfile-sha256` (removed before each install, written
  only after one works), so a later lane on the same tree and files skips
  the install.
- An install that changes uncommitted paths the check-only guard would
  count (an edited tracked file, a file that was already dirty edited again,
  or an untracked file outside the usual build artifacts; an ignored
  `node_modules` is fine) fails the check, so the agent is never blamed for
  them. atr puts those paths back (a file git has at HEAD is checked out
  from HEAD, any other is removed) and writes no note, so a retry installs
  and checks again. This runs after every install attempt, one that failed,
  timed out or was killed included. A path atr could not put back is
  remembered in the git dir, and the next attempt fails until it is clean.
  When `git status` cannot be read before the install, nothing is installed
  and the check fails. Whatever sits at the note's path after an install is
  removed; atr writes its own note only once every check passed. A workspace that is not a git tree skips this check.
- A lockfile or `package.json` must be a regular file of at most 64 MB.
  `node_modules` must be absent or a real folder, not a symlink, and the
  note is read only as a small regular file (a symlink is removed, never
  followed). A note the checkout itself carries (in HEAD or the index) is
  never trusted: the install runs.
- A missing folder, no lockfile, a failed install or no `node_modules`
  afterwards sends the task to `needs_attention` with check `e2e deps`. A
  Yarn 2+ package must use `nodeLinker: node-modules`, not Plug'n'Play.
- `atr cancel --force` or a stop of `atr serve` during the install kills
  its process tree like an agent's, and the agent does not start (a stop
  queues the task again).
- `e2e_dir` does nothing without `preflight = true` (`atr doctor` warns).

### Simulator idle shutdown (`[proof] simulator_idle_shutdown_minutes`)

A booted iOS Simulator keeps several GB of memory and a few hundred
processes after the proof lane that booted it has ended. On by default:
when a worker (macOS) has had no iOS lane running or queued for
`simulator_idle_shutdown_minutes` (default `20`), atr runs
`xcrun simctl shutdown` on the simulators **it booted itself**. `0` turns it
off: atr then neither records nor shuts anything down.

- An iOS lane is a proof lane that is not an Android lane (`<key>-ios`, an
  `atr:<name>:ios` label, or a proof label with no lane).
- Which simulators atr booted: when an iOS lane starts and no other iOS lane
  runs, every simulator already booted is the operator's and is never shut
  down. A simulator booted while an iOS lane runs is atr's. A simulator
  booted while no iOS lane runs is the operator's. When the snapshot at a
  lane's start fails, nothing booted during that lane is claimed. The lists
  are kept in the state db, so a restart keeps them.
- One the operator boots by hand **while** an iOS lane runs counts as atr's
  (atr cannot tell the two apart). Set the key to `0` on a host where you do
  that.
- No shutdown while an iOS lane is running or queued on that host; each
  shutdown is one `simulator idle shutdown` line in the log.
- `atr status` shows `simulators: 1 booted by atr (iPhone 16); shutdown
  planned …; last shutdown …` and `/status` has a `simulators` object
  (`idle_shutdown_minutes`, `booted_by_atr`, `next_shutdown`,
  `last_shutdown`). Both read the state db only.
- Linux and a Mac without a working `xcrun simctl` do nothing.
  `ATR_SIMCTL=off` in the service's environment does the same; the test
  runner sets it.
- The saved state (state db `meta` key `simulator_idle`) is written in a
  newer shape since the emulator shutdown shares its code. A downgraded atr
  cannot read it and starts with empty lists: it then shuts nothing down
  until its next iOS lane.

### Emulator idle shutdown (`[proof] emulator_idle_shutdown_minutes`)

A running Android emulator keeps several GB of memory after the proof lane
that started it has ended. On by default: when a worker has had no Android
lane running or queued for `emulator_idle_shutdown_minutes` (default `20`),
atr runs `adb -s <serial> emu kill` on the emulators **it started itself**.
`0` turns it off: atr then neither records nor stops anything. The key is
independent of `simulator_idle_shutdown_minutes`; the ownership rules are
the same.

- An Android lane is a proof lane whose lane is `android` (`<key>-android`
  or an `atr:<name>:android` label). A proof label with no lane is not one,
  and iOS lanes never touch the emulators.
- Which emulators atr started: the running emulators come from
  `adb devices -l`. When an Android lane starts and no other Android lane
  runs, every emulator already running is the operator's and is never
  stopped. An emulator that appears while an Android lane runs (checked
  every minute and when it ends) is atr's. One that appears while no
  Android lane runs is the operator's. A device that is gone leaves the
  lists. When the snapshot at a lane's start fails, nothing started during
  that lane is claimed. The lists are kept in the state db, so a restart
  keeps them.
- An emulator's serial is its console port, and a new emulator gets it as
  soon as the old one exits. So atr also records the AVD name of each
  emulator it owns (`adb -s <serial> emu avd name`; it is also the name
  `atr status` and `/status` show, filled in once the console answers). An
  owned serial that comes back with another AVD is another emulator: atr
  forgets it and never stops it. What stays indistinguishable is the same
  AVD started again on the same serial between two snapshots (at most a
  minute apart).
- Only `emulator-<port>` serials are looked at: a physical device (USB or
  network `adb`) is never on a list and never stopped.
- One the operator starts by hand **while** an Android lane runs counts as
  atr's. Set the key to `0` on a host where you do that.
- No shutdown while an Android lane is running or queued on that host,
  checked again right before each `emu kill`, so a lane queued during the
  pass keeps the emulators left. Each shutdown is one
  `emulator idle shutdown` line in the log.
- A failed `emu kill` is logged and not tried again: atr stops tracking that
  emulator (`last_shutdown.failed`). A lane whose run is aborted takes no
  last snapshot, so an emulator it started is taken for the operator's and
  left up. Both err on the side of leaving an emulator running.
- `atr status` shows `emulators: 1 started by atr (emulator-5554); shutdown
  planned …; last shutdown …` and `/status` has an `emulators` object
  (`idle_shutdown_minutes`, `started_by_atr`, `android_lanes_busy`,
  `last_android_lane`, `next_shutdown`, `last_shutdown`). Both read the
  state db only.
- A host without `adb` (on `PATH` or under an SDK's `platform-tools`, as
  `atr doctor` finds it) does nothing. `ATR_ADB=off` in the service's
  environment does the same; the test runner sets it.

### Serve restart recovery

```toml
[restart]
resume = true
```

A task that was in flight when `atr serve` went away is queued again on the
same worktree/session. The first message of the resumed turn tells the worker
the previous turn was cut off by an atr restart and to check the worktree, git
history, and remote before repeating any outside action. The task
status/result shows `interrupted by atr restart; resuming`. There are two
ways `atr serve` goes away, and they are handled at different moments.

**A stop.** launchd or systemd sends SIGTERM (`atr service restart --force`,
an upgrade with `--force`, a logout, a shutdown), or you press Ctrl-C.
`atr serve` handles it: before it kills the agent CLI of a running task it
ends that task's turn as `restarted` and queues the task again, and the log
names each one (`task interrupted by the stop of atr serve`, with `task=`).
Then it kills the agent process trees, releases the runner lock and exits. The
next `atr serve` finds the task `queued` and runs it. A stop never ends a task
as `failed`, and a task can be stopped and resumed any number of times. A task
that was claimed but had no agent running at that moment (its workspace was
being set up, or the checks after its turn were running) is queued again the
same way. The stop takes well under a second. If something holds the process
after it, `atr serve` exits by itself 30 seconds after the signal, which is
inside what a service manager allows (launchd: 60 seconds at the most on
macOS 27.2.1; systemd: 90 by default).

**A death.** `atr serve` was killed (SIGKILL, a crash) or the host went down,
so nothing could be written. The next `atr serve` does it at start: it kills
an agent CLI that outlived the old process, and re-queues each task whose turn
was open (CLI process gone, worktree still on disk, a run had already
started). This resume happens at most once in a row per task: it counts as the
one automatic re-queue, and a second death while that recovery turn is still
in flight is `needs_attention` via `[selfheal]`. That limit is for a task that
takes `atr serve` or the host down every time it runs. A stop does not count
towards it. A missing worktree skips the re-queue.

In the state db both kinds of run have the outcome `restarted`; the exit code
is `-15` for a stop and `-2` for a death.

`held` tasks and live TUI / ask owners are left alone in both cases.
`resume = false` turns both off and keeps the old fail-on-restart behaviour (a
stop still kills the agent CLIs); self-heal still re-queues a dead process
once unless `selfheal.reap = false`.

### Self-heal

```toml
[selfheal]
enabled = true
reap = true
settle = true
cleanup = true
check = true
interval = "30s"
check_interval = "5m"
stuck_timeout = "10m"
artifact_age = "14d"
slot_grace = "2m"
disk_min_mb = 512
health_dir = "~/.local/state/atr"
lock_files = ["~/.local/state/m1-runner.lock"]
# prune_dirs = ["~/.local/share/atr/evidence"]
summary_names = ["summary.md"]
```

Serve runs this on `interval` so the hand-run operator bot can stay frozen.

- **reap.** A serve-owned `running` task whose agent PID is gone (or that
  never started past `stuck_timeout`) is re-queued **once** (`outcome=reaped`,
  continue prompt). A second death, or a death after `[restart]` already
  resumed (`outcome=restarted`), marks `needs_attention`. Live PIDs,
  in-flight runs, TUI `cli-*` keys, and `held` tasks are never touched. A
  missing worktree skips the one re-queue and goes straight to
  `needs_attention`. Killing a live agent while serve is still up is closed
  by the supervisor as `outcome=failed` and is **not** reaped — the reaper
  covers orphans after serve itself died. The in-serve health check does not
  self-request HTTP `/health` (CLI `atr doctor` still does).
- **settle.** Stored `waiting` (shown as `idle`) with a sealed `summary.md`
  (non-empty and `chmod a-w`, or a line `<!-- atr-sealed -->` /
  `sealed: true`, also under `.atr/`) becomes `done`. JSON and the database
  keep `waiting` until settle; `atr status` / `atr tasks` already show `idle`.
- **cleanup.** Terminal worktrees past `artifact_age`, pool slots of finished
  tasks, explicit `lock_files` (default only `~/.local/state/m1-runner.lock`)
  whose holding PID is dead **and** whose mtime is older than `stuck_timeout`,
  and old subdirs of `prune_dirs`. A live PID is never removed. Running,
  queued, and in-flight tasks keep their slot, as does any task whose status
  changed inside `slot_grace` (default `2m`) so a just-queued or just-retried
  task cannot lose the slot it is about to use. Reclaiming a leftover slot
  from a finished task does not change the new task's status. If a slot is
  still cleaned under a `waiting` (idle) task that never got a session, that
  task is re-queued (unconsuming its last run if needed) instead of left idle.
  atr's own pidfile is never touched.
- **check.** Doctor plus queue checks (stuck runs, retries exhausted, all
  providers in cooldown, disk below `disk_min_mb`) written atomically to
  `{health_dir}/health.json` and a one-line `{health_dir}/health.txt`. A new
  FAIL (or recovery from FAIL) appends a line to `{health_dir}/health.log`
  (`timestamp kind message`, rotated at about 1 MiB) and runs `[notify] command`
  with `ATR_ALERT_KIND=selfheal_failed` / `selfheal_recovered` and
  `ATR_ALERT_SOURCE=selfheal`, de-duplicated. There is no Telegram poller.

`atr selfheal status` (also a `selfheal:` line on `atr status` and
`selfheal` on the dashboard JSON) shows the last health snapshot and recent
actions. Every action is logged at INFO with task key and reason.
`enabled = false` turns the loop off.

### Self-check (`[selfcheck]`)

```toml
[selfcheck]
enabled = true
interval = "10m"
fix = true            # false = detect and alert only
alert = true          # false = record only (atr doctor --live)
stall_after = "30m"
held_after = "10m"
assign_after = "30m"
slot_idle = "1h"
```

Serve runs one sweep a minute after start, then every `interval`. It looks
for stuck work, applies the safe fix, and alerts once for the rest.

| Check | Finds | Safe fix |
|-------|-------|----------|
| `stall` | A live (PID alive) serve-owned run with no output or liveness touch for `max(stall_after, provider heartbeat_timeout)` | Stop the turn and resume the same session with a continue prompt, **once** per task. A second stall alerts. |
| `held` | A task `held` behind `after` deps that are no longer failed (done, retried, or running again), held longer than `held_after` | Put it back to `queued`; the scheduler re-checks its deps. |
| `provider` | An enabled provider in cooldown (limited) or degraded (failing) | none: alert |
| `worker` | Hub mode: a remote `[[worker]]` whose `/status` does not answer | none: alert |
| `assignment` | Hub mode: a lane the hub assigned, with no task on the worker after `assign_after` | Remote lane not moved yet: mark it for reassignment (same as `/hub reassign`); the hub moves it on its next poll. A local lane or one already moved alerts. |
| `slot` | A pool slot (`.atr/wt/...`) whose tasks are all done, failed, or cancelled, idle for `slot_idle`, with uncommitted changes | Save the changes under `refs/atr/leftover/<slot>-<ts>`, then `reset --hard` and `clean -fd`. |
| `listener` | This serve's HTTP `listen` does not answer a TCP connect (skipped on port 0) | none: alert |

A dead PID is not a stall: `[selfheal]` reaps it. Tasks that are queued,
running, held, idle (`waiting`), needing attention, or in flight keep their
slot untouched.

**Alerts.** Problems the sweep cannot fix go out as one Telegram message per
sweep (only problems not alerted before) and, with `[hub] enabled` and
`[notify.tincan] enabled`, one urgent Tincan wake per agent: the repo's
`notify_agent` for a repo problem, else `[hub] notify_agent`. A problem
alerts again only after a sweep where it was gone.

**Viewing.** `atr doctor --live [--json]` prints the last sweep from the
state DB (age, host, fixed and open per check) and probes `listen` from the
CLI. The sweep line is FAIL when the last sweep is older than
`2 × interval + 1m` (serve down or the loop stopped), and the listener line
is FAIL when `listen` does not answer. Exit 1 on any FAIL.

### Cleanup (`[gc]`)

```toml
[gc]
daily = "03:00"
on_task_end = "delivered"
worktree_retention = "14d"
shadow_min_age = "7d"
pool_idle_days = 7
pool_clean = ["target"]
pool_git_gc = true
min_free_gb = 0
warn_size_gb = 20
event_retention = "30d"
run_retention = "30d"
session_files = false
```

gc never removes work that is not delivered. A tree with uncommitted files,
a tree whose commits are only on the task's own branch, the tree of a
`needs_attention` or `held` task, and a pool slot a task holds
(`atr slots`) all stay. `atr gc --dry-run` lists what a run would remove and
what it keeps, with the reason for each.

- **`daily`.** `atr serve` runs gc once a day at this time (`HH:MM` in
  `display_timezone`). The default is `03:00`. `""` or `"off"` turns the
  daily run off; a config that already has `daily = ""` stays off. A run
  that removes nothing still logs one line:
  `gc daily: nothing to remove (kept 2 worktrees, 3 pool slots; ...)`.
- **`on_task_end`.** What happens to a task's own worktree
  (`<worktree_root>/<repo>/<key>`, used when `[cache] worktree_pool = false`)
  when the task ends: success, failure, cancel or timeout.
  - `delivered` (default): the tree is removed at once when it is clean and
    all of its work is delivered, that is, no uncommitted file and no commit
    that only the task's own branch has. A tree that does not pass stays.
  - `save`: the same, and for a `failed` or `cancelled` task the leftovers
    are first saved as a commit under `refs/atr/leftover/<task>-<unix-ts>`
    in the repo, then the tree is removed. A finished (`waiting`) task with
    undelivered work still keeps its tree.
  - `off`: trees stay until `worktree_retention`.

  The branch `<prefix>/<key>` stays in the repo. A follow-up or a retry of
  the task gets a new tree on that branch, so it continues where it left
  off. Shadow tasks, compare arms and TUI sessions are not touched here.
- **`worktree_retention`.** The older rule, still applied by every gc run:
  the tree of a finished, failed or cancelled task that is clean and older
  than this is removed. `atr gc --force` also removes dirty ones.
  `shadow_min_age` keeps a shadow task's tree at least that long. Right
  before a tree is removed the task is read again: one that got a follow-up
  or started a run in the meantime keeps its tree, with `--force` too. gc
  and a starting run take turns on a lock file beside the state db
  (`<state_db>.tree-lock`, mode `0600`, named after the resolved path of
  the state db), so an `atr gc` typed by hand is safe while `atr serve`
  runs on the same state db, also when the two were given different
  spellings of its path.
- **`pool_idle_days`.** A pool slot (`.atr/wt/<provider>-<n>`) that nothing
  has used for this many days is removed when its tree is clean and every
  commit in it is on some branch or ref. The next task that needs the slot
  creates it again, and a task that comes back to its own removed slot
  continues on its branch. A slot is never removed while a task holds it,
  is queued, running or `needs_attention` on it, or when this state db has
  no task for it. `0` never removes a pool slot.
- **`pool_clean`.** Directories, relative to the slot, that hold build
  output. In an idle slot that is not clean (so it stays), gc removes the
  files git ignores under these directories and nothing else
  (`git clean -X`): a tracked file or an untracked file that is not ignored
  is work and stays. `[]` cleans nothing.
- **`pool_git_gc`.** After gc removed or cleaned a slot it runs
  `git gc --auto` in that repo. git repacks only when its own thresholds
  say so and keeps every ref.
- **`min_free_gb`.** When the volume of `worktree_root` has less free space
  than this, gc runs at once, with or without `daily`, and at most once an
  hour while it stays low. Such a run also removes the `pool_clean` build
  output from every slot that is not held or in use, idle or not. `0`
  (default) is off.
- **`warn_size_gb`.** `atr doctor` warns on the `worktrees` line when
  `worktree_root` holds more than this. `0` is off.
- **`event_retention`, `run_retention`.** Events and finished runs older
  than this are deleted. Usage rows are kept.
- **`session_files`.** Also delete finished CLI session files, from known
  per-CLI directories only. Off by default.

`atr doctor` has two lines for this: `gc` (the daily time and the last day
it ran, or `off`) and `worktrees` (how much `worktree_root` holds, split
into pool slots and task worktrees, how many worktrees of finished tasks
and saved `refs/atr/leftover/*` refs are left, and the free space). The
sizes are counted at most once a day, and again after a gc run.

### Host resource gate

```toml
[host]
enabled = true
max_load = 0.85          # 1-minute load / cores; 0 ignores CPU
min_memory_mb = 512      # available RAM for a start; 0 ignores memory
min_testing_memory_mb = 0   # testing floor; 0 uses min_memory_mb (scheduler wiring is separate)
max_memory_pressure = "off" # "off" | "normal" | "warn"; off does not look at kernel pressure
min_memory_free_pct = 0  # 0..=100; 0 ignores. Available memory as a percent of installed RAM
max_swap_used_mb = 0     # swap used, MiB; 0 ignores swap
settle = "30s"           # gap between starts while gating is on
gate_cooldown = "0s"     # clean time after a block before the next start; 0s adds none
max_total = 0            # testing + coding at once; 0 = no cap. Research is not included.
max_testing = 0          # proof / testing tasks at once; 0 = no cap
max_coding = 0           # coding tasks at once; 0 = no cap
max_research = 0         # light research tasks at once; 0 = no cap
max_heavy = 0            # heavy runs at once: atr coding runs + device proof lanes + live external markers; 0 = no cap
adaptive = false         # opt-in: let max_total rise to max_total_adaptive on an idle host
max_total_adaptive = 0   # testing + coding while load and memory are under the two keys below; must be > max_total
adaptive_max_load = 0.5  # load per core under which the adaptive room is open
adaptive_min_available_pct = 30  # available memory (percent of installed RAM) at or above which it is open; 0 ignores
external_jobs_dir = ""   # marker dir for outside heavy jobs (first token = pid); empty = off
external_job_ttl = "6h"  # a marker without a readable pid counts this long after its mtime
build_jobs = 0           # CARGO_BUILD_JOBS / RUST_TEST_THREADS on a busy host; 0 = auto
build_jobs_load = 0.7    # load per core at which build_jobs applies; 0 = never
nice = 0                 # nice increment (0..=19) for agent and verify children; 0 = off
verify_wait = "5m"       # longest wait for the host gate before verify commands; 0s = no wait
# runner_lock_path = "~/.local/state/runner.lock"   # optional, see below
```

#### Heavy runs, external jobs, and build parallelism

A cargo build or `cargo test` can use every core, so a few at once (atr's own
plus another tool's) can push the load far past the start gate after the
tasks have started. These keys keep that in check:

- `max_heavy` (default `0`, off) caps **heavy runs**: atr coding runs, proof
  lanes that boot a simulator or emulator (an iOS or Android proof lane), plus
  live external markers. A further coding task or device lane stays `queued`
  with `waiting: heavy runs full (3/3: 2 atr, 1 external)`. Proof lanes also
  keep their own `max_testing`; research and a plain check-only task are not
  heavy.
- `external_jobs_dir` (default empty, off): a directory outside tools (another
  agent CLI, a CI runner, a script running `cargo test`) drop a marker file
  into while they run. The first whitespace token of the file is the job's
  pid; a dead pid does not count (dead markers are ignored, never deleted).
  A marker without a pid counts until it is `external_job_ttl` old. Hidden
  files and subdirectories are skipped. Example wrapper:
  `echo $$ > ~/.local/state/heavy-jobs/grok-$$; cargo test; rm -f ~/.local/state/heavy-jobs/grok-$$`.
- `build_jobs_load` (default `0.7`): when the 1-minute load per core is at or
  above this as an agent CLI or a verify command starts, atr sets
  `CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` in that child's env to
  `build_jobs`, or (with `build_jobs = 0`) to `cores / (2 × heavy runs)`,
  never below 2. A variable already set in atr's own env (or by the provider)
  is left alone. `0` turns this off; `[host] enabled = false` too.
- `nice` (default `0`, off): agent CLIs and verify commands run with this
  `nice` increment, so `atr serve` (scheduler, HTTP, dashboard) keeps CPU
  when the host is saturated.
- `verify_wait` (default `5m`): before verify commands run, atr waits (polling
  every 10s) while the host gate would hold a new start, up to this long, then
  runs them with the capped parallelism above. `0s` runs them at once.

`/status` and the dashboard `host` object carry `available_memory_mb` and
`total_memory_mb` (the installed RAM, `null` when it cannot be read) beside
`load` and `cores`, and add `heavy`
(`{atr, device, testing, external, external_names, max}`; `atr` is coding
runs plus device lanes), `compute` (`cores`,
`load1`, `load5`, `load_per_core`, `available_memory_mb`, `total_memory_mb`,
`memory_available_pct` (also under its old name `memory_free_pct`),
`free_disk_mb`, `power` = `ac` / `battery` on laptops or
`null`, and the `build_jobs` cap that applies now), and `limits` (this host's
`max_load`, `min_memory_mb`, `min_memory_free_pct`, `max_heavy`, and slot
caps, `max_total` being the one that applies now, and `adaptive`). The hub
uses those for placement. The host line says memory once, as `13.1 of 48 GB
available (27%)` (`13.1 GB available` when the installed RAM is unknown), then
the macOS memory pressure tier as its own signal, and adds
`heavy 2/3 (1 external)` when `max_heavy` is set or a marker is live. A held
queued task's `why` in `atr status`, `/status`, and the dashboard's queued
table names the reason (`waiting: CPU load …`, `waiting for a coding slot: 3
of 3 in use by <tasks>`, `waiting: heavy runs full (…)`).

`max_total`, `max_testing`, `max_coding`, and `max_research` default to `0`,
which does not limit concurrency, so an existing config keeps today's
behaviour. A task that would pass a cap stays `queued` (it is not failed).

#### Adaptive admission (`[host] adaptive`)

The caps are fixed counts, so a big idle host still runs at most `max_total`
testing + coding tasks. With `adaptive = true` (default `false`, so nothing
changes until it is set) atr may go above `max_total`, up to
`max_total_adaptive`, while the host has room:

- load per core is under `adaptive_max_load` (default `0.5`),
- available memory is at least `adaptive_min_available_pct` (default `30`) of
  the installed RAM (`0` ignores it; an unknown reading keeps the room shut),
- and the macOS memory pressure tier is not `warn` or `critical`.

When any of those fails atr backs off: it admits nothing new above
`max_total` until the host is under them again (tasks already running keep
running). `max_total` is always allowed (with the start gate above), and the
other caps (`max_testing`, `max_coding`, `max_research`, `max_heavy`) stay hard
ceilings. Above `max_total` starts are one `settle` apart, so the load average
sees each new task before the next. Adaptive needs `max_total > 0` and
`max_total_adaptive` above it; otherwise it does nothing and `atr doctor` warns
in its `host slots` line.

The host line and `/status` show the limit that applies now and why:

```text
slots testing 1/2, coding 0/4, research 0, total 1/6 (adaptive: load 0.15/core, 24.0 GB available)
slots testing 1/2, coding 2/4, research 0, total 3/3 (adaptive: held: memory pressure warn)
```

`/status` `host.slots.total.max` is the limit now (`fixed_max` is
`max_total`), and `host.adaptive` is `{open, limit, max_total,
max_total_adaptive, why}`. The hub heartbeat reports the same limit, so the
hub places work by it.
`atr status` adds `host.slots` and, when any cap is set, a `slots …` fragment
on the host line. A queued task's `why` names the full slot and the tasks in
it: `waiting for a testing slot: 1 of 1 in use by app-40-ios` (the first three
holders, then `and N more`; `waiting for a testing or coding slot: …` when
`max_total` is the cap that is full). `atr tasks <key>` shows the same text
as a `wait` line, and the serve log has one INFO line when the wait starts,
with the setting: `waiting for a testing slot: 1 of 1 in use by app-40-ios
([host] max_testing = 1; it starts when a slot is free, another provider does
not help) task=app-41-android`. The cap is per host and per task type, so a
free provider does not start the task.

Research does **not** count against `max_total`. It is a light, API-bound
turn (about the same steady RAM as one coding CLI, well under 1 GiB). Folding
it into `max_total` would leave it queued behind a multi-hour proof even when
the host still has room. `max_research` is its own cap. On a measured Mac mini
(M4 Pro, 48 GiB) and an M1 Pro Mac (32 GiB), a safe set is `max_testing = 1`,
`max_coding = 3`, `max_total = 3` (either 3 coding, or 1 testing + 2 coding),
and `max_research = 3` beside that mix.

The caps are per host. Each host reads them from its own config, so set them
on every host that runs tasks (the hub host and each worker):

```sh
atr config set host.max_testing 1
atr config set host.max_coding 3
atr config set host.max_total 3
atr config set host.max_research 3
atr doctor
```

`atr config set` reloads the service (SIGHUP), so no restart is needed, and a
running task is never stopped by a new cap. `atr doctor` prints one
`host slots` line:

```text
ok    host slots             testing 1, coding 3, research 3, total 3, heavy off
```

With no cap set the line is `no caps set (14 cores, 48 GiB); only the
load/memory gate limits how many tasks run at once`. That is a warning on a
hub that also runs tasks itself (`[hub] enabled = true` with a `local = true`
worker) and informational everywhere else, including a hub-only config, which
runs no tasks. On a hub, doctor also prints one `hub slots <worker>` line per
reachable remote worker, read from that worker's `/status`. It is a warning when the worker reports no caps,
because the hub then treats every slot there as free. `atr worker list` prints
`slots: no caps set` for such a worker.

Classification uses what atr already stores (first match):

1. **Exempt** (no slot): TUI keys `cli-*`, Telegram assistant keys `tg<chat>`,
   roles `reflect` and `plan`.
2. **Testing**: label `atr:test` or `proof`, a label in `[hub] proof_labels`,
   `[hub] proof_class_label`, a proof key (`*-ios` / `*-android`), or
   `check_only` on a task that is not scratch. Scratch is workspace `none` or
   a key `scratch` / `scratch-*`.
3. **Coding**: output `pr`, `branch`, or `patch`. A research label does not
   override this. Research that builds is coding.
4. **Research**: label `research` or `atr:research`, check-only scratch,
   output `text`, `triage`, or `issue_comment`, or workspace `none`.
5. **Coding**: label `atr:code`, and every other git or dir task.

`check_only` on a normal repo runs the repo checks, so it is testing.
`check_only` on scratch is research. A research task with a proof label or a
non-scratch `check_only` is testing.

`[[provider]] max_parallel = 0` defers to these host caps (no per-provider
limit). The worktree pool is then sized to the widest host cap, or 4 when
every host cap is still `0`. An omitted `max_parallel` stays `1`. Ollama still
runs one task per model.

Before starting a new task, atr samples host load and available memory (macOS
and Linux). Available memory is one figure, used for the line, the gates
(`min_memory_mb`, `min_memory_free_pct`, adaptive) and what the hub sees; its
percent is that figure over the installed RAM. Linux available memory
(`MemAvailable`) and swap come from `/proc/meminfo` (sysinfo only if that file
cannot be read). macOS memory comes from `host_statistics64` as free
(including speculative) + inactive + purgeable pages, the memory the OS can
hand out without paging, without subtracting compressed pages (before v0.1.40
that subtraction often read 0 MiB and held every queued task). macOS also
reads `kern.memorystatus_vm_pressure_level` (`normal` / `warn` / `critical`),
a separate signal, and `vm.swapusage`. Before #508 the line also showed
`kern.memorystatus_level` as `% memory free`, a different measure that
contradicted the GB figure; atr no longer reads it.
A missing reading fails open: available memory of 0 counts as unknown, and an
unreadable pressure level, free percent, or swap does not hold a start.
`max_memory_pressure`, `min_memory_free_pct`, `max_swap_used_mb`,
`min_testing_memory_mb`, and `gate_cooldown` default off, so an existing config
keeps the load and `min_memory_mb` gate only. Over a limit, the task stays
`queued` (it is not failed and does not burn `task_timeout`). `atr status` and
`/status` `host` show `memory_pressure`, `memory_available_pct`, `swap_used_mb`,
and `waiting`. After a block clears, `gate_cooldown` (when set) requires that
long of clean samples before the next start, on top of `settle`. While the
gate is on, queued work starts one at a time with `settle` between starts so a
burst does not pile on. A chat turn (Telegram or Slack assistant, TUI) does not
wait out `settle` and does not start the gap for other work (#540). `enabled = false` turns the gate off. Separate from
per-provider `max_parallel`. `min_testing_memory_mb` is the floor a testing
start will use once task-type admission calls it; the default scheduler path
still uses `min_memory_mb`.

`runner_lock_path` (optional, default empty): a mkdir-style lock directory some
host tooling uses to keep heavy jobs (emulators, gradle) exclusive. atr does
not create it, and there is no `atr unlock` command. An empty path is not
configured and is not reported as held. When the path is set, atr releases it
as a task becomes terminal (done, failed, timeout, cancel, stall-kill) and when
`atr serve` shuts down, if the lock's `owner` is that task or the lock is
already stale. Release stops pids named by `pid`, `task_pid`, and `metro_pids`
and their still-living children, plus a listener on `metro_port` when that file
is present, then removes the directory (renamed aside first, so a crash cannot
leave a pid-less directory that still counts as held). atr also remembers dev
servers it saw during the run, including a `setsid` process later reparented to
pid 1, and stops those even when the lock directory is already gone. `/status`
reports `runner_lock` (`{configured, held, stale, since, owner, foreign}`).
`held` is true when the directory exists, its pid is alive, and its owner task
is still `running` or `queued` (or the owner is not a task and the lock is
under two hours old, below). A dead pid, an owner whose task is terminal, or
an owner that is missing or not a task once the lock is two hours old, is
`stale` (free): that pass logs the reason, stops leftover pids from
the lock, and removes the directory. The same cleanup runs from the self-heal
and gc ticks. A directory with no readable pid and a live owner counts as held.
atr writes `owner` as the task key when a listed pid is that run's CLI or
one of its descendants (checked while the run is live and again when it
ends), so a host script's fixed name or old key does not stick. An owner that
is a different running or queued task is never rewritten. The `owner` string alone never decides a kill: a listed pid of a live
run is never reaped. A lock whose owner is not a live or queued task, and
whose pids are not a live run, stays while its pid is alive and `started` is
under two hours (`runner_lock.foreign` on `/status`), then is reaped (reason
`owner-ttl`). The
worker logs that once per owner and time. The hub sends one Telegram message
for that state, and a `[notify.tincan]` ping to `default_agent` when that is
set; a worker `/status` poll that fails does not count as a new state. It is an infra alert, not a task alert, and it does not go to a task's
`notify_agent`. Every reap is logged as `runner lock reap` with its owner,
reason, and pids. The CLI still gets `ATR_TASK_KEY`.
`/status` also reports `capabilities` (`ios`: `xcrun simctl help` works on
macOS; `android`: `adb` on `PATH` or under `platform-tools` of an Android SDK,
see [Android SDK](#android-sdk-android_home); cached for ten minutes). The
JSON holds no secrets; [hub mode](HUB.md) reads it. A stale lock is cleared as
a side effect of that read.

### Hub mode (`[hub]` and `[[worker]]`)

Opt-in. With `[hub]` absent or `enabled = false` nothing changes. Design,
labels, fail path and follow-ups: [HUB.md](HUB.md). The same keys are in
[`config/example.toml`](../config/example.toml) as commented lines, grouped by
the file they go in (`hub.toml` or the worker's config).

```toml
[hub]
enabled = false
intake_labels = ["atr:go"]    # The app team labels an issue with one of these
coding_labels = []            # intake labels that go whole to one worker (coding slot)
research_labels = []          # intake labels that need a free research slot; empty = none
review_labels = []            # intake labels for a read-only CLI + agy review of a pull request (#356); empty = off
proof_labels = []             # optional, same as the default for intake labels not listed above
proof_class_label = ""        # added on a proof claim (empty = off); may also be an intake label
coding_class_label = ""       # added on a coding claim (empty = off); may also be an intake label
research_class_label = ""     # added on a research claim (empty = off); may also be an intake label
review_class_label = ""       # added on a review claim (empty = off); may also be an intake label
repos = []                    # [[repo]] names the hub watches; empty = all enabled [[repo]] with a GitHub slug
poll_interval = "60s"         # GitHub intake (>= 5s)
status_poll_interval = "2m"   # worker /status, outcomes, retries (>= 5s)
retry_once = true             # retry a local lane / move a remote lane once
notify_agent = "app-team"     # the one Tincan agent that gets the end-wake; default "" = no end-wake (doctor warns)
review_status_prefix = "atr"  # review lane commit statuses: <prefix>/review-cli, <prefix>/review-agy
listen_agent = ""             # reserved, unused (workers push over HTTP; see [hub_report] below)
audit_comment = false         # post "atr-hub: assigned ..." on the issue
ack_timeout = "3m"            # unclaimed lane must show a task by then, else reassigned or released (0 = off); a worker that already has the lane's task keeps it (#363)
cycle_max_age = "6h"          # open cycle closes as expired after this age (0 = off)

[[worker]]
name = "mhost"                 # letters, digits, - or _; unique
label = "atr:mhost"            # default atr:<name>; starts with atr:, no lane suffix; unique
local = true                  # this process; at most one local worker (a hub-only service has none)
capabilities = ["ios", "android"]   # default both; omitted or [] = both
preferred_capabilities = []   # soft: ["ios"] = take ios first while free; must be in capabilities
proof = true                  # false = coding-only: never an ios/android proof lane; capabilities must then be left out
daytime_only = false
window = ""                   # HH:MM-HH:MM; default 08:00-20:00 when daytime_only. Zone is `timezone`, else the display timezone
timezone = ""                 # IANA zone for `window`; empty = display_timezone
weekends = true               # false = no new lanes on Saturday and Sunday (UTC)
aliases = []                  # extra names for /drain, /undrain and `atr worker drain --name`
runner_lock = false           # treat the worker's /status runner_lock.held as busy
enabled = true
drain = false                 # true = no new lanes, in-flight lanes finish
hold = false                  # operator hold from drain; a window or weekend rule does not clear it

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"   # required for a remote worker; http(s), no token
```

A coding-only worker (a host with no mobile tooling or fixtures) sets
`proof = false`. The hub then never gives it an `ios` or `android` proof
lane, not even when it is the only free worker and not as the target of a
failed lane's move; coding, research and review placement are unchanged. An
omitted `capabilities` and an explicit `capabilities = []` both still mean
both platforms; a value other than `ios` or `android` is still an error, and
so is `proof = false` together with a capability. `atr worker list` shows
such a worker as `coding-only` (`--json`: `"proof": false`, empty
`capabilities`), the hub's `/status` `hub_placement.workers[]` carries the
same `proof` and `capabilities`, and its dashboard card says it tests nothing.

```toml
[[worker]]
name = "host-c"
status_url = "https://host-c.example/status"
proof = false
```

`preferred_capabilities` is a soft preference (#663). Two workers that can
both take `ios` and `android` are otherwise ranked by compute headroom, so a
small difference in load can swap which one gets which platform. With
opposite preferences, free workers take the platform they prefer first, then
headroom, running tasks and config order break ties as before. It never
holds a lane back. When the preferred worker is running a proof, its runner
lock is held, it is draining or it is offline, any other eligible worker
takes the lane, and a free worker with room for two takes both. A worker
busy with coding is not skipped: a free worker with room for both lanes
takes them first, but when no worker has room for both, the coding-busy
worker may get the lane it prefers while a free worker takes the other. A
failed lane still moves to another eligible worker. Each value must be `ios` or `android` and one of the
worker's effective `capabilities` (so not with `proof = false`); anything
else is a config error, which `atr doctor` reports when it loads the file.
Omitted or `[]` keeps today's ranking. The doctor's `hub worker <name>` line
names the preference (`prefers ios`).

```toml
[[worker]]
name = "host-a"
status_url = "https://host-a.example/status"
preferred_capabilities = ["ios"]

[[worker]]
name = "host-b"
status_url = "https://host-b.example/status"
preferred_capabilities = ["android"]
```

On a worker, `[hub_report]` pushes task reports and a heartbeat to the hub
(off unless `hub_url` is set; see
[HUB.md](HUB.md#worker-reports-and-heartbeats)):

```toml
[hub_report]
hub_url = ""                  # base URL of the hub's listener, e.g. "https://mhost.example.ts.net"; empty = off
worker = ""                   # this host's [[worker]] name on the hub; required with hub_url
heartbeat_interval = "30s"    # 5s to 10m; a task report goes out within about 2s regardless
command_token_file = ""       # file with the hub's key: this bot sends it to POST /hub/command, the worker checks it on POST /worker/chat, and reports carry it; empty = all three off
trust_plain_http = false      # true = act on a plain-http hub_url to another host (only on a network that already encrypts between hosts)
```

`hub_url` must start with `http://` or `https://` and hold no user, query or
fragment. A trailing `/hub/report` is accepted. A process that is both the hub
and its `local = true` worker reports in process and needs none of this. The
hub needs no key for reports: it accepts them from any `[[worker]]` it lists.
Chat commands sent to the hub need one (`command_token_file`, below).

Use `https://` for a hub on another host (for example Tailscale Serve), or
`http://` to loopback for a hub on this host. With a plain `http://` hub_url
to another host (#555) the worker still reports, but it does not act on what
the hub answers, since anyone on the path could change it: it ignores the
hub's `cancel` list (a chat `/drain <worker> --cancel` cancels nothing there),
its `drain` word (the worker's page does not say draining) and the upgrade
slot and hold, so `[upgrade] follow_hub` stays off. The key is never sent over
it either. Delivery is not protected: the worker still takes the hub's
"stored" answer for its held cards and chat replies, so someone on the path
can drop or fake those; only `https://` protects them. It logs one warning, and `atr doctor` warns with `hub report
transport`. `trust_plain_http = true` acts on the answers again; set it only
on a network that already encrypts and authenticates traffic between hosts
(a VPN or tailnet). The hub reads a worker's `/status` without following
redirects, and warns (in its log at start and in `atr doctor`, `hub worker
<name> transport`) about a `status_url` that is plain http to another host.

`command_token_file` is one key shared by the hub and every worker: any host
that holds it can drain workers on the hub, send reports under any worker's
name, and on every worker run task commands, listings and provider switches,
and queue same-branch tasks. Treat every holder as fully trusted
([hub-and-workers.md](hub-and-workers.md#trust-model-one-shared-key)).

Compute-aware placement (all optional; see [HUB.md](HUB.md#compute-aware-placement)):

```toml
[hub]
placement = true              # project load/memory before assigning; false = slots and free/busy only
placement_max_load = 0.85     # per-core limit when a worker does not report its own [host] max_load

[hub.allowed_workers]         # absent key = every worker; repo and class lists combine (both must allow)
"acme/app" = ["mhost", "m1"]   # a repo: its GitHub slug, or its [[repo]] name (app = [...])
coding = ["mhost", "m1"]       # class: coding | proof | research | review

[hub.author_agents]           # review end-wake (#356): pull request author's GitHub login -> Tincan agent; others get notify_agent
"my-bot" = "codex-win"

[hub.cost.coding]             # estimated cost of one task; defaults shown
cores = 4.0
memory_mb = 4096
[hub.cost.proof]
cores = 3.0
memory_mb = 6144
[hub.cost.research]
cores = 0.5
memory_mb = 512
```

`[hub.cost]` keys other than `coding`, `proof`, and `research`, a negative
`cores`, or a negative `placement_max_load` are config errors.

### Worker human-prompt and CLI login health checks (`[prompt_alert]`)

Opt-in, per-worker checks (#510), off by default. Both flags are independent
and can be turned on separately on the workers that need them. Results ride on
the worker's `[hub_report]` reports to the hub; **only the hub notifies**
(through its Telegram and Slack bot, text only). The worker never sends chat
messages itself for this feature, even when the hub is unreachable.

```toml
[prompt_alert]
enabled = false               # macOS workers only: check for prompts waiting on a human (ignored on non-macOS)
interval = "5m"               # how often to check for prompts; 1m to 1h
login_check = false           # macOS and Linux: daily CLI login health check for enabled providers
login_interval = "24h"        # how often to check saved CLI logins; 1m to 7d
login_warn_before = "72h"     # report logins expiring within this window; 1h to 30d
```

**macOS human prompts (`enabled = true`).** Every `interval`, a macOS worker
checks for dialogs or states that wait on a person:

- `auth_prompt` — password / authorization dialog (`SecurityAgent`, which also
  draws keychain prompts; reported as `auth_prompt` because window titles are
  never read)
- `keychain_prompt` — dedicated keychain prompt UI (`Keychain Circle Notification`)
- `permission_prompt` — TCC "would like to access" request (`UserNotificationCenter`,
  confirmed by visible dialog window metadata when available; note that
  `UserNotificationCenter` can also display other background-app dialogs)
- `update_prompt` — software-update or restart popup (`SoftwareUpdateNotificationManager`,
  `SoftwareUpdateLauncher`, `InstallAssistant`, confirmed by visible window
  metadata when available)
- `loginwindow` — no console user logged in at the desktop (`/dev/console`
  owned by `root` or reported as `loginwindow`)

**No screen capture and no extra macOS permissions.** There is no screenshot
option, no screen-capture code, and no Screen Recording or Accessibility
permission request anywhere in atr:

- Process listing (`ps` / `sysctl KERN_PROC_ALL`) and `/dev/console` ownership
  need no special permission.
- Window metadata (`CGWindowListCopyWindowInfo`) reads only owning PID
  (`kCGWindowOwnerPID`), window layer (`kCGWindowLayer`), and bounds
  (`kCGWindowBounds`), resolving each PID against the process list. It never
  reads window titles (`kCGWindowName`) and never depends on owner names
  (`kCGWindowOwnerName`).
- **Session context:** `CGWindowListCopyWindowInfo` returns `NULL` outside a
  GUI security session (such as an SSH shell or a LaunchDaemon). Run the worker
  in its Aqua LaunchAgent desktop session; if the window list is unavailable,
  atr logs it once and falls back to `SecurityAgent` (`auth_prompt`) and
  `/dev/console` (`loginwindow`) without counting long-lived
  `UserNotificationCenter`, update, or keychain helper processes as open
  prompts.
- **Login window caveat:** Because atr's macOS LaunchAgent uses
  `LimitLoadToSessionType = Aqua`, after a reboot with nobody logged in at the
  desktop the worker service is not running yet and cannot report `loginwindow`
  (the hub's stale-heartbeat view applies instead). `loginwindow` can only be
  reported while the worker process is still running and the console has no
  logged-in user.
- On non-macOS workers, `enabled = true` is ignored and logged once at startup.

**Daily CLI login health check (`login_check = true`).** Runs on both macOS and
Linux workers every `login_interval` (default `24h`). Checks the saved logins
of enabled `claude`, `grok`, `codex`, `cursor`, `agy` (Antigravity), and
`opencode` providers (skipping local `spark` and `ollama` providers):

- Reports each CLI as `ok`, `expiring` (within `login_warn_before`, default
  `72h`, with expiry time in UTC), `expired`, `logged_out`, or `unknown`.
- **No secret values and no keychain prompts:** only status and expiry
  timestamps are read; token, refresh-token, and API-key values are never
  logged, stored, or sent. macOS keychain checks (`cursor`, `agy`) are
  presence-only (`security find-generic-password` without `-w` / `-g`, bounded
  timeout) so they never block or raise a keychain dialog. On Linux, `cursor`
  runs bounded `cursor-agent status`.
- **Unreadable status is `unknown`:** a locked macOS login keychain or an
  unreadable credential file is reported as `unknown`, not `logged_out`, and
  sends no alert.
- **Interaction with the legacy daily auth probe:** atr also has a built-in
  worker-side daily auth probe (`src/auth_probe.rs`) that warns 24 hours before
  expiry from the worker itself when `login_check = false`. When a worker turns
  on `[prompt_alert] login_check = true`, that older worker-sent daily alert is
  suppressed so the hub sends the single alert without duplicates.

Hub-side notification events (`human_prompt`, `login_health`), alert wording,
deduplication, and restart persistence:
[HUB.md](HUB.md#human-prompts-and-cli-login-health).

### Follow the hub's version (`[upgrade] follow_hub`)

Opt-in, off by default (#418). With it off a worker behaves as before: it
never asks the hub for an upgrade slot and never upgrades by itself. On a
worker that reports to a hub over HTTP (`[hub_report] hub_url`):

```toml
[upgrade]
follow_hub = false            # true: upgrade to the hub's exact version when idle, one worker at a time
```

The worker goes to the hub's exact `major.minor.patch` (never "latest",
never a downgrade, never past the hub), only while it is idle (no running,
queued or open-session work; busy, it looks again after 1, 2, 4 … up to 30
minutes) and only while it holds the hub's one upgrade slot. After the swap
it restarts its services and waits up to 3 minutes for the new worker to
answer `/health` with the new version; if it does not, it puts the backup
back (as `atr rollback` does, but without its idle check) and waits 6 hours
before the next try. A release whose notes have a line that starts with
`LOCKSTEP` or `WORKERS-FIRST` is not followed (roll it out by hand). The worker sends `upgrade_done` or `upgrade_failed` to the usual
channels (`[telegram] events`, `[notify.tincan] events`). Rules and order:
[hub-and-workers.md](hub-and-workers.md#follow-the-hubs-version).

On the hub:

```toml
[hub]
upgrade_hold = false          # true: hand out no upgrade slot (a release you roll out by hand)
command_token_file = ""       # file with the key a worker's chat bot sends to POST /hub/command, and the hub sends to a worker's POST /worker/chat and POST /worker/task; empty = off
assistant_worker = ""         # where the hub's chat bot runs the assistant: "local" (or "hub") = in the hub service itself, a [[worker]] name, "hub-host" (the worker on this host), or empty = the hub picks a worker and keeps it
assistant_hosts = []          # chat turn placement order, e.g. ["hub", "least_loaded"]: "hub" (the worker on this host), "least_loaded", or a [[worker]] name; empty = assistant_worker / the hub's kept pick
assistant_move_after = "60s"  # with assistant_hosts: a turn still queued on a busy worker after this long moves to an idle one; 0 = never
pr_watch = false              # opt-in per-PR watch (#511): default off; [[repo]] pr_watch overrides per repo
pr_watch_interval = "5m"      # how often the hub checks open pull requests (min 5s)
pr_watch_quiet_after = "120m" # quiet threshold for one owner ping on open labelled PRs/issues; 0 = off
pr_watch_max_tries = 2        # max automatic same-branch fix tries per PR before sending back to the repo owner
```

**Per-PR watch** (`[hub] pr_watch`, off by default; `[[repo]] pr_watch` opts individual repos in or out): plain-code hub check with no LLM turn. On `pr_watch_interval`, the hub checks open pull requests on opted-in repos (one GraphQL call per PR, honouring per-owner GitHub tokens and backing off on rate limits). On a merge conflict or red required check, it queues one same-branch coding task via `POST /worker/task` (using `[hub] command_token_file` / `[hub_report] command_token_file`, or in process for `local = true`), deduped by `(repo, PR, head SHA, failure kind)` and capped at `pr_watch_max_tries` (default `2`) per PR; after the cap it sends the PR back to `[[repo]] owner` (a try that finished without moving the PR head tells that owner once for the head) through the `[notify.tincan]` sent-back outbox. Open hub cycles are skipped, unresolved review threads are reported without auto-fixing, and open labelled PRs or active labelled issues quiet for `pr_watch_quiet_after` receive one owner ping per quiet period. Rules: [HUB.md](HUB.md#per-pr-watch).

`command_token_file` (on the hub, and under `[hub_report]` on the worker that
runs the chat bot) lets `/drain`, `/undrain`, `/hosts` (`/hub`,
`/swarm`) and `/hub cycles`, `/hub reassign`, `/hub reset` from Telegram or
Slack work when the bot and the hub run in different services: the bot shows
the hub's view and the hub applies the change. Both files hold
the same key (any long random string, for example
`openssl rand -hex 32 > ~/.config/atr/hub-command.token && chmod 600 ~/.config/atr/hub-command.token`;
on one host both settings can name the same file). atr never logs or shows the
key. The bot sends it only over `https://` or to a hub on loopback. This
forwarding is the fallback for a bot that stays in the worker service; a bot
in the hub service runs these commands itself. Details:
[hub-and-workers.md](hub-and-workers.md#drain-and-undrain-from-chat-on-a-split-host).

The same key works the other way when the bot runs in the hub service: the
hub's bot hands `/add`, `/code`, `/test`, `/task`, `/diff`, `/steer`,
`/cancel`, `/retry`, `/approve`, `/pr`, replies to task messages and taps on
the worker's buttons to a worker's `POST /worker/chat` (key in `[hub]
command_token_file` on the hub and `[hub_report] command_token_file` on each
worker; `https://` or loopback `status_url` only). A worker with
`[hub_report] hub_url` and `command_token_file` set takes Telegram and Slack
tasks from the hub even with its own bot off (an explicit `[[source]]` entry
still decides). Keep `[telegram] allowed_chat_ids` on the worker: it answers
only those chats. `atr service move-bot hub` does not write the key; `atr
doctor` warns with a `chat bot key` line while the bot is on in `hub.toml`
and the hub, or the worker on the same host, lacks it or holds another one.
Details:
[hub-and-workers.md](hub-and-workers.md#task-commands-through-the-hub).
The same route and key carry the listings (#494): `/tasks`, `/usage`,
`/shadow`, `/repos`, `/providers`, `/doctor`, `/tokens` and `/diag` from the
hub's bot go to every worker and come back one message per worker, and
`/enable`, `/disable` and a `/providers` change go to the worker named as
`<worker>/<provider>` ([hub-and-workers.md](hub-and-workers.md#listings-and-provider-switches-through-the-hub)).

`assistant_worker` (#447 part 3): with the bot in the hub service, chat with
the assistant, its commands (`/new`, `/model`, `/assistant`, the agent's,
items', automations', skills' and suggestions' commands) and taps on its
buttons go to one worker over the same route and key; `/watch` goes to every
worker. That worker runs the turn with its own `config.toml`: its
`[telegram.assistant]`, `[telegram.agent]` memory folder, items, automations,
skills and suggestions settings, and its `<worktree_root>/_src/assistant`
workspace. Turn the assistant on there. Empty: the hub picks the worker on its
own host when it is up, else the first that is up, keeps it, and moves only
when it does not answer (saying so in the chat). `hub-host`: the worker with a
loopback `status_url`. The answers say which worker ran them. The answers
ride on the worker's reports, which carry its `[hub_report]
command_token_file` key as a bearer token (to an `https://` or loopback
`hub_url` only): with the key the hub keeps their buttons (Confirm, Retry,
an item's replies), without it only their links. Details:
[hub-and-workers.md](hub-and-workers.md#the-assistant-through-the-hub).

**Assistant in the hub service** (#549): `assistant_worker = "local"` (`"hub"`
is another name for it) runs Telegram and Slack assistant turns in the hub
service itself, with no worker and no `POST /worker/chat` hop. The hub uses
its own `hub.toml`: `[telegram.assistant]` (turn it on there) and its
providers (the CLIs must be installed and logged in on the hub's host),
`[telegram.agent]` persona and memory folder, items, automations, skills and
suggestions, its own state db for sessions and its `<worktree_root>/_src/assistant`
workspace. Give the hub its own `worktree_root` when the worker on the same
host also ran the assistant: `atr doctor` on `hub.toml` warns when the two
share it. The hub's scheduler starts only these chat turns; task commands,
listings, `/watch`, replies to task messages and taps on a worker's buttons
still go to the workers as above, and so do `/code`, `/test`, `/add` and the
other task commands the assistant proposes (a worker's Confirm card).
`/providers` starts with `Chat (hub service): <order>` and the hub's own
provider list; `atr doctor` (on `hub.toml`) has a `hub assistant` line with
that order and warns when `[telegram.assistant]` is off or a listed provider
is not an enabled `[[provider]]` in `hub.toml`. `assistant_hosts` is ignored
in this mode. A `[[worker]]` named `local` or `hub` keeps the older meaning
(the setting names that worker). A forwarded chat turn (`POST /worker/chat`)
is sent once more when the connection is reset, with the same message id, so
a worker that already took it does not queue it twice; a task command or a
tap is not sent again.

`assistant_hosts` (#525) places every chat turn by load instead of keeping
one worker. The hub tries the entries in order and takes the first worker
that is not busy: `hub` (also `hub-host`) is the worker on the hub's own host
(the hub service runs no turns itself), `least_loaded` is the lightest worker
(lower load per core, then more available memory, then fewer tasks), and
any other entry is a `[[worker]]` name (so a worker named `hub`, `hub-host`
or `least_loaded` cannot be listed by name). `least_loaded` keeps each chat (and
topic) on the worker it used last while that worker is not busy, so its session (and the
provider's prompt cache) stays warm. A worker is busy when its host gate
would hold a new turn (`/status` `host.waiting`: load, memory, pressure,
swap, cooldown) or its load per core is over its `[host] max_load` (else
`placement_max_load`). When every listed worker is busy, the lightest of them
takes the turn; a drained or held worker only when no other is up. An entry
that names no worker that is up is skipped; when no entry matches one, the
lightest worker takes the turn. Each
worker keeps its own conversation, memory, items and reminders, so a chat
that moves starts a fresh session there. Empty (the default) keeps the
behaviour above: `assistant_worker`, else the hub's kept pick;
`assistant_hosts` wins when both are set.

With `assistant_hosts` set, the hub's Telegram "thinking" message shows the
turn's state, edited in place: `⏳ queued on worker <name>: <why>` while it
waits, `⏳ <agent> is thinking… (worker <name>)` once it runs, and `moved
from worker <name> (<why>)` after a move. `assistant_move_after` (default
`60s`, `0` = never): a turn still queued after this long moves to a worker
that is not busy. The old worker drops it only while it has not started (an
older worker that does not know the move keeps it), and the new one gets the
turn's messages, in order, as one message in one request; when that request
fails the old worker takes them back as they were (by the drop's mark, so
nothing is sent twice), and a hand-back whose answer is lost is asked again.
A worker where the chat already has a turn queued or running is never moved
to. The hub reads the workers' `/status` every 30 seconds while
`assistant_hosts` is set, so placing a turn uses that read instead of
reading inside the turn. A follow-up sent while the turn waits
or runs stays on the same worker and joins it. A turn waiting behind the
chat's reply still running there is tended until that reply ends; its own
wait starts then. A turn moves at most twice. Slack turns are placed the same
way, but their message does not change, they are never moved, and a Slack
follow-up is placed again on its own. A turn longer than one chat request
(4096 bytes) stays where it is. Details:
[hub-and-workers.md](hub-and-workers.md#chat-turns-on-the-least-loaded-worker).

`[hub.allowed_workers]` keeps a repo (or a class) on named workers: an issue
of that repo is only ever assigned or moved to a worker in its list, and it
waits when none of them can take it. A key that matches no `[[repo]]` and no
class, a repo that is not in `[hub] repos`, a name that is not a `[[worker]]`,
or a list with no enabled worker still loads; `atr doctor` (`hub
allowed_workers`) and `atr worker list` (`allowed: warning: …`) say what is
wrong. Recipe: [hub-and-workers.md](hub-and-workers.md#keep-a-repo-on-named-workers).

`[hub.author_agents]` (#356) sends the end-wake of a review cycle
(`review_labels`) to the agent of the pull request's author: key = GitHub
login (any case), value = Tincan agent name (checked like `notify_agent`).
An author not listed, and every other cycle, wakes `notify_agent` as before.
Empty (the default) changes nothing.

Smart router inside the hub (all optional; see [hub-and-workers.md](hub-and-workers.md#smart-router)):

```toml
[hub.router]
# enabled = true                # omit to follow [hub] enabled; true enables on a single host too
spark_provider = "spark"        # provider promoted first for easy / monitoring tasks
quota_threshold = 0.90          # fallback per-window quota skip threshold in (0, 1]
easy_labels = []                # extra labels treated as easy (added to built-in monitoring/easy hints)
normal_labels = []
hard_labels = []

[hub.router.tiers]              # optional tier -> preferred provider order (reorders ONLY within the class list)
easy = ["spark"]
normal = []
hard = []
```

`[hub.router] quota_threshold` outside `(0, 1]` is a config error. Strict pins
(`provider:`/`model:` labels, `--provider`, `--model`) always bypass the router.

Validation (a bad value is a config error): worker names and labels are unique;
labels start with `atr:` and do not already carry `:ios`/`:android`; a worker
label is never an intake label; `proof_class_label`, `coding_class_label`, and
`research_class_label` may equal an intake label (the claim keeps that label;
the end of the cycle removes it). A task carries at most one class label;
`coding_labels`, `research_labels`, `review_labels`, and `proof_labels` are a
subset of `intake_labels` and disjoint; capabilities are `ios`/`android`; with the hub
enabled there is at least one enabled `[[worker]]`, at most one of them has
`local = true` (a hub-only service has none), and every remote worker has a
`status_url`. An intake label in none of those lists is a proof
label, so with only `atr:go` the kind is proof (iOS and Android lanes). Unknown
keys are ignored as everywhere else.

The hub reads each worker's `host.slots` from `/status` (see [Host resource
gate](#host-resource-gate)). A proof lane needs a free testing slot and a free
total slot. A coding issue needs a free coding slot and a free total slot. A
`research_labels` issue needs a free research slot and does not use total, so
it can still go to a host that is busy with testing or coding. A
`review_labels` pull request needs two free research slots, on one worker or
one on each of two (see [HUB.md](HUB.md#review-lanes)). Two proof lanes
on one worker need two free testing slots. A lane the hub has assigned but the
worker has not started yet counts as used. A missing `host.slots` object, or a
max of `0`, is not a cap, so unset keys keep today's assignment. `atr worker
list` prints each host's slot line when any cap is set. The dashboard `host`
object includes the same `slots` counts for this atr.

`atr config get|set` reaches `hub.<key>` and `worker.<name>.<key>`. Edit the
worker list with `atr worker list|add|remove|drain|undrain` (see [USAGE.md](USAGE.md#hub-workers)), and inspect or close cycles with `atr hub cycles` / `atr hub reset <repo>#<n>`. On a host with two services these need the hub's config: `ATR_CONFIG=~/.config/atr/hub.toml`.
`atr doctor` adds a `hub` line, an end-wake check (`[notify.tincan]` must be
on), a warning when a hub repo's `[[repo]] label` holds an intake label, and one
line per remote worker (`/status` reachable, GitHub auth, live capabilities); a
`daytime_only` worker that is off outside its window is a warning, not a
failure.

On every atr (hub or not), a `[[repo]] label` like `atr:m1:ios` makes a
lane-scoped task: key `<repo>-<issue>-ios`, plus one prompt line telling the
agent to run only that lane. See [GITHUB.md](GITHUB.md).

### Shared config (`[shared_config]`)

Opt-in. One copy of the provider class lists and the repo list for all
machines: the hub publishes it, workers pull it. Full guide:
[hub-and-workers.md](hub-and-workers.md#shared-config).

```toml
[shared_config]
serve = false          # hub: publish [labels.<name>] class lists and the hub-routed [[repo]] list at GET /shared-config
hub_url = ""           # worker: base URL of the hub's atr; empty = keep this file's own lists
worker = ""            # worker: its [[worker]] name on the hub; empty = [[repo]] label stays local
poll_interval = "60s"  # worker: how often to ask the hub (>= 1s)
```

`serve` and `hub_url` together are a config error (a host is the hub or a
worker). `hub_url` must be `http://` or `https://` with no user, query or
fragment. On a worker the hub's lists replace `[labels.<name>] providers`,
`strict` and `priority`, and set `notify_agent` (and, with `worker`, the label
list) on each `[[repo]]` with the same GitHub slug. Slots, platforms, paths,
`[[provider]]` blocks and tokens are never shared. The last pulled copy is
kept beside the state db as `<state db name>.shared-config.json` and applied
at every config load, so a restart with the hub down keeps the hub's lists.
Show it with `atr config shared`; edit the lists on the hub with `atr config
class set|remove`, `atr repos add|rm` or Telegram `/config class|repo`.
`atr doctor` adds a `shared config` line and warns on drift.

### Task `after` (dependencies)

A task can wait for one or more others to succeed (`done` or `waiting`):

```bash
atr add "deploy" --after build,test
```

Same field on inbox files, HTTP `POST /tasks`, and MCP `add_task` (`after`).
Cycles and unknown keys are rejected at create time. While a dependency is
still open the dependent stays `queued`. If a dependency fails, is cancelled,
or is deleted, the dependent goes to `held` (needs a human; notified once).
`atr retry <key>` on a held task clears the hold and the `after` list so it
can run. A new message to a held task does the same unless you pass a new
`after`.
Retrying the failed dependency itself releases its held dependents (and any
held behind them) back to `queued`: they wait while it runs, start when it
succeeds, and are held again if it fails again.

### Notify hook

```toml
[notify]
command = "~/bin/atr-alert.sh"  # sh -c; empty = off
timeout = "10s"
```

Runs for operator alerts (GitHub auth failed / recovered / token expiring,
Telegram unreachable 15+ min / recovered, self-heal health FAIL / recovered)
with `ATR_ALERT_KIND`, `ATR_ALERT_MESSAGE`, `ATR_ALERT_SOURCE`,
`ATR_ALERT_DAYS_LEFT`, `ATR_ALERT_TOKEN_ENV`, `ATR_ALERT_OWNER`
(`telegram_unreachable` / `telegram_recovered` for Telegram health;
`selfheal_failed` / `selfheal_recovered` and `ATR_ALERT_SOURCE=selfheal`
for `[selfheal] check`; `upgrade_done` / `upgrade_failed` with
`ATR_UPGRADE_VERSION`, `ATR_UPGRADE_FROM` and `ATR_WORKER` for a worker that
follows the hub, `[upgrade] follow_hub`). Telegram still fires too for GitHub alerts. See
[TROUBLESHOOTING.md](TROUBLESHOOTING.md#7-notify-hook).

### Tincan task pings (`[notify.tincan]`)

The Tincan sink is optional and off by default. `TincanConfig::default`
sets `enabled` to `false` (`src/config.rs`). With it off, atr never runs
`tincan`, and `atr doctor` shows `tincan disabled`.

Turn it on to push the same task-lifecycle events Telegram uses
(`src/notify.rs` `Event`) to an owning Agent Tincan teammate. Independent
of Telegram: both can be on.

Prerequisites: Agent Tincan is installed, and this host has joined a relay:

```bash
tincan join <code> --relay <url>
tincan ping <agent>
```

`tincan ping <agent>` is the quick check that the teammate answers before
you rely on the sink. If the mesh identity lives in a named file such as
`~/.config/tincan/<agent>.json`, point `bin` at a wrapper that exports
`TINCAN_CONFIG` (no secrets in the script). See
[TROUBLESHOOTING.md](TROUBLESHOOTING.md#7b-tincan-notify).

```toml
[notify.tincan]
enabled = true                 # default is false; true turns the sink on
bin = "tincan"                 # PATH name or absolute path
default_agent = "app-team"        # one lowercase name (no spaces or commas)
# Empty = finished, failed, needs_attention, stalled, cap_reached,
# review, held, cancelled, waiting_for_input, upgrade_done, upgrade_failed
# (opt-in `cache_miss` is excluded by default).
# Unknown names fail at load.
# events = ["failed", "needs_attention", "cap_reached"]
timeout = "10s"                # at least 100ms; kills the process group
urgent = false                 # --urgent on failed / needs_attention / cap_reached

[labels.proof]
notify_agent = "app-team"         # first matching task label wins (case-insensitive)
```

Owner for one event: a task-level owner if the task carries one, else the
first `[labels.<name>] notify_agent` in the task's label list, else
`default_agent`. A `needs_attention` event of a repo with `[[repo]] owner`
goes to that owner instead (once, on this same sink), and its message adds
`owner=<agent>` and `class=<class>`. The repo is found from the task's
checkout path (what the task row stores), its GitHub slug or `[[repo]] name`,
else the `<name>-` prefix of the task key. A wall-clock cap that parks the
task (the `cap_reached` event that ends with `marking needs_attention`) takes
the same decision as class `cap_exhausted`; the overflow to the next provider
does not. Classes: `tests_modified`, `cap_exhausted`, `verify_failed`,
`review`, `no_op`, `check_only_modified`, `nothing_delivered`, `other`. The
class is read from the reason line atr writes (the first line), never from
model text quoted after it. A class listed in `[notify] human_classes`
keeps the usual route above; a name that is not one of these classes matches
nothing. Both keys are empty by default, so nothing changes until you set
them:

```toml
[notify]
human_classes = []             # e.g. ["tests_modified"]; one of the classes above

[[repo]]
name = "app"
github = "example/app-repo"
owner = "app-bot"              # one Tincan agent name
```

One agent per event (`tincan ask <agent> "<msg>" --notify --json`).
`--about <request-id>` is added when the task came from a Tincan request
(not stored on the task row yet, so omitted until intake sets one).
The ping is fire-and-forget (about 10s timeout covering message build +
`tincan`, rate-limited warning on failure). One event = one ping. The child
environment is scrubbed like verify (no `ATR_*` or token vars). Messages are
short structured lines (task, label, repo, issue/PR, event, status after the
transition, branch/SHA when known, dashboard URL, UTC) with secrets redacted.
`dashboard=` is `[dashboard] public_url` or the local listen URL (no Tailscale
probe).

`atr doctor` checks the binary and `tincan ping <agent>` when this sink is
enabled. The ping passes `--wait` of at least 20s, or `notify.tincan.timeout`
when that is longer (a real pong often takes 10–12s): reachable is `ok`,
a ping accepted/queued by the relay that has not ponged within the budget is
`ok` (`slow`, not a warning), and an unreachable relay, refused/unknown peer,
or non-zero failure without acceptance is warn `failed`. See
[TROUBLESHOOTING.md](TROUBLESHOOTING.md#7b-tincan-notify).

### GitHub token

Put `ATR_GH_TOKEN=<fine-grained PAT>` in `~/.config/atr/shadow.env` (0600),
never in config. See [GITHUB.md](GITHUB.md#one-token-for-atr).

Repos from several owners: fine-grained PATs are single-owner, so map each
owner to its own env var (or use `atr github token set <owner>`):

```toml
[github.tokens]
your-user = "ATR_GH_TOKEN_YOUR_USER"
YourOrg = "ATR_GH_TOKEN_YOURORG"
```

See [GITHUB.md](GITHUB.md#per-owner-tokens).

## Sources

Omit `[[source]]` to keep current defaults: GitHub follows `[github].enabled`,
MCP/CLI/HTTP are on, Telegram follows `[telegram].enabled`, inbox is off.
Listing a kind overrides **only** that kind.

```toml
[[source]]
kind = "inbox"
enabled = true
dir = "~/.local/share/atr/inbox"
poll_interval = "5s"
# max_bytes = "256k"   # inbox file cap; default max_prompt_bytes

[[source]]
kind = "github"
enabled = false
```

### Inbox folder

Off unless a `[[source]] kind = "inbox"` entry with `enabled = true` (the
default for a listed entry) and a `dir` exists. `dir` is required, `~` is
expanded, and the folder plus `accepted/`, `failed/`, `results/` are created on
first poll. `poll_interval` defaults to `5s` (minimum 1s). Inbox files larger
than `max_bytes` (default `max_prompt_bytes`, 256 KiB) are moved to `failed/`
with an `.error.txt` reason. CLI, HTTP, and MCP prompts use the same cap.
Reload with SIGHUP or restart the service.

atr reads files ending `.toml` or `.json` (names starting with `.` are skipped,
so write `.x.toml` then rename). Fields (TOML shown; JSON uses the same names):

```toml
# ~/.local/share/atr/inbox/fix-typo.toml
title = "Fix typo in notes"      # optional; default is the first prompt line
prompt = "Fix the spelling mistakes in notes.txt. Change nothing else."
                                 # required; `body` (alias `text`, `message`) also works
dir = "~/notes"                  # local folder workspace (edit in place)
# repo = "my-repo"               # git workspace: watch repo name, owner/name, or path
# workspace = "none"             # git | dir | none; default none when no dir/repo
output = "reply"                 # reply (default) | text | webhook | issue_comment (GitHub tasks)
                                 # pr | branch | patch need a git workspace
# webhook = "https://example.com/hook"   # for output = "webhook"
# patch = "/tmp/fix.patch"       # for output = "patch"
# key = "notes-typo"             # optional task key; auto-allocated otherwise
# provider = "claude"            # optional provider/driver hint
# shadow = false
```

After pickup the file moves to `accepted/` if it was queued, or to `failed/`
with the reason in `<name>.error.txt` if it could not be parsed or queued
(missing prompt, bad dir/repo, git-only output without a repo). With
`output = "reply"` the finished result is written to `results/{key}.json`.

`atr add "…"` (optional `--dir` / `--repo` / `--output`) and `POST /tasks`
enqueue a generic task. `GET /tasks/{key}` and `GET /tasks/{key}/result` read
it back (`/result` needs the bearer token unless asked on the machine itself, #555). Output kinds: `reply` (default, answer the source), `pr`,
`issue_comment`, `branch`, `patch`, `text`, `webhook`.
`POST /tasks` accepts optional header `Idempotency-Key` (JSON `idempotency_key`
is a fallback) and optional `files` / `attachments` (`name` plus `text` or
`content_base64`). A replay of the same key and request returns the existing
task; a different body or files with the same key is HTTP 409. Attached files
land in the worktree by filename when the run starts. MCP `add_task` has the
same `idempotency_key` and `files` arguments.

## Submit and the local API

`atr submit` talks to the local HTTP API (`127.0.0.1:7420`). If serve is down
it writes SQLite directly. Exit `0` = accepted, `75` = the task was busy so
the message was queued, `1` = error. `atr add` uses `POST /tasks` the same way
and sends a fresh `Idempotency-Key` on that create, so one add is one task if
the request is delivered twice.

## Service and edits

`atr service install` writes two services: the worker, **`dev.atr.serve`**
(macOS LaunchAgent) or `atr.service` (systemd `--user`) with
`ATR_ROLE=worker` on `config.toml`, and the hub, **`dev.atr.hub`** or
`atr-hub.service` with `ATR_ROLE=hub` on the `hub.toml` beside it. It does so
on a single host too. When there is no `hub.toml` yet it writes one from
`config.toml` and saves what it changes
([runbook](runbooks/HUB-MIGRATION.md); `atr service unsplit` undoes it).

| `atr service …` | Does |
|---|---|
| `install` | hub and worker. `--role worker` or `--role hub` installs one; `--role both` is one process that is hub and worker; `--dry-run` prints and changes nothing |
| `restart` | the worker, then the hub. `--only hub` or `--only worker` restarts one |
| `uninstall` | stops and removes both (`--only` for one) |
| `unsplit` | undoes the move to two services from its backup |

`install`, `restart`, `unsplit`, `atr upgrade` and `atr rollback` restart the
worker, so they refuse while it has running, queued or open-session work;
`--force` (not on `upgrade` / `rollback`) interrupts it. Restarting only the
hub never interrupts a task. A host whose `[hub_report] hub_url` points at
another machine gets the worker service only.

`atr init` will not replace a loaded `dev.atr.serve` job, and will not install
a service when `ATR_CONFIG` or the config path is not the default, unless you
pass `--force-service`. A non-default config gets distinct LaunchAgent labels
derived from the config path (`dev.atr.serve.<8 hex>`, `dev.atr.hub.<8 hex>`).
`atr providers` and Telegram `/config set`
keep comments, back up the file as `<file>.bak` (`config.toml.bak`), and SIGHUP the daemon. If the
LaunchAgent of an older product name is still loaded, pass its label with
`atr service install --legacy-label <old-label>` so install can stop that job
before writing the current ones (never `dev.atr.serve` or `dev.atr.hub`: the
flag deletes the plist it names, and atr refuses both). Two copies of
`atr serve` must not run on one config: the hub and the worker each have
their own config, `listen` and state folder.

On Linux, atr runs as a systemd user service, which stops when you log out.
To keep it running after logout or reboot without logging in, run
`sudo loginctl enable-linger $USER` once (needs sudo). Check it with
`loginctl show-user $USER -p Linger`.

`atr tasks rm` and `atr gc --tasks` delete finished, failed, cancelled, or
`needs_attention` task rows (no live run). Running and queued tasks are refused.

## Choosing the driver provider and model

atr picks a provider for a task in this order:

1. **Strict model pin** (`--model`, `model:` label, compare arm). That provider only, even when it is outside a class list. Busy or cooling means wait.
2. **Telegram assistant list** (`[telegram.assistant] providers`) for a `tg<chat>` task with no per-chat pin. Unchanged by class labels.
3. **Driver role, task provider, or soft hint** (`driver` for a plan/review role, `task.provider`, `provider:` label, `--provider`). A name outside a **strict** class list is skipped. A name inside the list may still win, ahead of the class order. A non-strict list leaves this step as it is today.
4. **Label class list** (`[labels.<name>] providers` on a label the task already has). First listed provider that is enabled, capable of every `needs:` / `needs` capability, and not busy, cooling, or limited. `Use` runs it. `Wait` (the listed ones are only busy, cooling, or limited) waits and does not use an unlisted provider. `NoneUsable` (every listed name is disabled or missing its CLI): a non-strict list falls through; a strict list returns no provider and the task waits. `atr status` shows `why` as `waiting on class …` or `no provider left in class …`. A task may carry only one class label (a `[labels.<name>]` with a non-empty `providers` list). `atr add --labels`, `POST /tasks` and MCP `add_task` reject a second one up front with `more than one class label: a, b (one allowed)`. A task that already has two never starts: it ends `needs_attention` with that reason, shown in `atr status` and the dashboard.
5. **TUI list** (`[tui] providers`) for a `cli-*` session.
6. **Global order** (`[[provider]]` file order).

On failover, a strict class list stops when every name on it has been tried. The task then takes the same path as any task with no fallback left (`failed`, or queued again while a listed provider is cooling). The failure text names the list (`no provider left in class atr:code (strict): …`).

Runnable tasks are ordered by label `priority` first (lower first; a task with no class priority counts as 0), then the existing cache-window, same-provider batch, and age keys. A later `atr:test` task at priority 0 starts before an earlier `atr:code` task at priority 10.

| What | Config | Default when empty |
|------|--------|--------------------|
| **Driver** (planning + review) | top-level `driver = "<provider name>"` | `grok` if that provider is enabled, else the first enabled `[[provider]]` |
| **Class list** (tasks that carry the label) | `[labels.<name>] providers`, `strict`, `priority` | global `[[provider]]` order; `strict` false; priority 0 |
| **Workers** (no class list) | `[[provider]]` order + `enabled` | first available provider in order |
| **Telegram assistant** (free-text chat) | `[telegram.assistant] providers` (ordered list), else `provider` | every `[[provider]]`, Grok Build (`kind = "grok"`) first, then file order; the first that is not busy, cooling or limited (it does **not** use `driver` or a class list) |
| **TUI / ask** (bare `atr` / `atr tui` / `atr ask`) | session pin, then `--provider`, then `[tui] providers`, after any class list | first available provider in order (it does **not** use `driver`) |

The model is always per provider: `[[provider]] model` (empty = the CLI's own
default). There is no per-task model override; to run a task on another model,
add a second `[[provider]]` with that model and send the task to it.

```toml
driver = "claude"            # or "grok", "cursor", "codex", "agy", or any [[provider]] name

[[provider]]                 # order = worker preference
name = "claude"
kind = "claude"
model = "opus"

[[provider]]
name = "grok"
kind = "grok"

[telegram.assistant]
enabled = true
provider = "grok"            # optional; empty (and no providers) = grok-kind first, then file order
# providers = ["grok", "codex", "claude"]  # optional ordered list; wins over provider

# Optional TUI / ask order (bare `atr` / `atr tui` / `atr ask`). Empty = global [[provider]]
# order after the session pin and --provider.
# [tui]
# providers = ["grok", "claude"]
# theme = "dark"            # "dark" (default), "light", or "plain" (NO_COLOR forces "plain"; ATR_TUI_THEME overrides)

# Class lists. The label on the task is the class; nothing else is inferred.
# Testing is not strict (a fully unusable list falls through to the global order).
# Coding is strict (never a provider outside the list). Lower priority starts first.
[labels."atr:test"]
providers = ["claude", "grok", "agy", "spark"]
priority = 0

[labels."atr:code"]
providers = ["claude", "agy", "grok", "spark"]
strict = true
priority = 10
```

`atr providers`, `atr status` (text and `--json`), the dashboard, and
`atr doctor` show each class list, for example
`class atr:test: claude > grok > agy > spark` and
`class atr:code (strict): claude > agy > grok > spark`. Doctor warns when a
listed provider is disabled; that warning does not fail the run.

Set or change a class list (comments kept, same path as Telegram
`/config set`):

```bash
atr config set labels.atr:test.providers '["claude","grok","agy","spark"]'
atr config set labels.atr:test.priority 0
atr config set labels.atr:code.providers '["claude","agy","grok","spark"]'
atr config set labels.atr:code.strict true
atr config set labels.atr:code.priority 10
```

The assistant `providers` list is an ordered preference for chat turns. Each turn uses the
first listed provider that is enabled and not busy, cooling down,
rate-limited or at quota. If a run on it hits a limit or fails, the turn
moves down the list. While every listed provider is only busy or cooling,
the turn waits (it does not use an unlisted provider). If none of them can
run at all (all disabled or missing their CLI), it falls back to the normal
behaviour (first available in order). Names must match a `[[provider]]`
(load and `atr config set` refuse unknown ones). An empty or missing list
keeps the single `provider` key. If both are set, `providers` wins and
`atr doctor` warns.

Set or change it:

- CLI: `atr driver` (show), `atr driver set claude --model opus`,
  `atr driver set grok`, `atr driver clear` (back to the default). Order and
  models: `atr providers move <name> --to 1`, `atr providers model <name> <model>`.
- Telegram: `/config set driver codex`, `/providers model cursor <model>`,
  `/providers move <name> <n>`, `/config set telegram.assistant.provider claude`,
  `/config set telegram.assistant.providers ["grok","claude"]` (CLI: `atr config set telegram.assistant.providers '["grok","codex","claude"]'`),
  `/config set labels.atr:code.strict true`.
- Per task: `atr add --provider codex --model gpt-5.6-sol "…"`, `"provider"`
  and `"model"` in `POST /tasks` JSON or on the MCP `add_task` tool, or the
  issue labels `provider:codex` and `model:gpt-5.6-sol`. Checked at intake.
  Setting a model pins the task strictly to the named provider (no fallback);
  `--provider` alone stays a soft preference. See
  [USAGE.md](USAGE.md#per-task-provider-and-model).

Examples: `atr driver set grok` (recommended; enables Grok extras),
`atr driver set claude --model opus`, `atr driver set cursor`,
`atr driver set codex --model gpt-5-codex`.

Fallback (not for a task that set a model, and not to a provider outside a strict class list): a preferred provider (driver, or a
per-task `provider`) that is disabled or has no CLI is skipped and the next provider in order is used; if
it's busy (`max_parallel`, counted across every live TUI and serve owner
in `state.db`) the task waits. A TUI turn shows `provider at limit` rather
than starting a second CLI. Quota or rate-limit failures during
a run fail over to the next provider like any worker.

Verify: `atr driver`, `atr providers` (order + models), the dashboard meta
line (`driver <name>`), `atr status --json | jq .driver`, and `atr doctor`
(each `cli` line shows path and version).

## Other commands

`atr gc --dry-run`, `atr shadow report --since 7d`, `atr tasks rm`,
`atr usage --period 30d --by provider`.

## Provider capabilities

`capabilities = ["browser", "desktop"]` on a `[[provider]]` marks which
providers may take tasks with matching `needs`. Top-level `desktop_check`
overrides graphical-session detection. See [NEEDS.md](NEEDS.md).
