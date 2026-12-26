//! `config/example.toml`, generated from the schema table (#557): the prose
//! between keys is verbatim text, every key line is a `Line` whose doc comment
//! is the doc text of its row in `schema::KEYS` (a key that repeats, like the
//! keys of each `[[provider]]`, carries its own doc).

use super::schema::KEYS;

pub enum Part {
    /// Lines copied as they are (headers, prose, blank lines, table lines).
    Raw(&'static str),
    /// One `key = value` line, live or commented.
    Line {
        table: &'static str,
        key: &'static str,
        commented: bool,
        /// The TOML value the example shows.
        value: &'static str,
        /// Whatever follows the value on the line (a trailing comment).
        tail: &'static str,
        /// `None` = the row's doc.
        doc: Option<&'static str>,
    },
}

/// The text of `config/example.toml`.
pub fn render() -> String {
    let mut out = String::new();
    for p in LAYOUT {
        match p {
            Part::Raw(t) => out.push_str(t),
            Part::Line {
                table,
                key,
                commented,
                value,
                tail,
                doc,
            } => {
                let doc = doc.unwrap_or_else(|| {
                    KEYS.iter()
                        .find(|k| k.table == *table && k.key == *key)
                        .map(|k| k.doc)
                        .unwrap_or_else(|| panic!("no schema row for [{table}] {key}"))
                });
                if !doc.is_empty() {
                    for l in doc.split('\n') {
                        if l.is_empty() {
                            out.push_str("#\n");
                        } else {
                            out.push_str(&format!("# {l}\n"));
                        }
                    }
                }
                let hash = if *commented { "# " } else { "" };
                out.push_str(&format!("{hash}{key} = {value}{tail}\n"));
            }
        }
    }
    out
}

#[rustfmt::skip]
pub static LAYOUT: &[Part] = &[
    Part::Raw(r#"# atr config. `atr init` writes this file. Reload a running daemon with SIGHUP
# (`atr providers` edits do that) or `atr service restart`.
#
# A provider block can be just name + kind. CLI path, flags, and reported_usage
# are filled from the kind. Set any field to override.

"#),
    Part::Line { table: "", key: "listen", commented: false, value: r#""127.0.0.1:7420""#, tail: "", doc: None },
    Part::Line { table: "", key: "state_db", commented: false, value: r#""~/.local/share/atr/state.db""#, tail: "", doc: None },
    Part::Line { table: "", key: "worktree_root", commented: false, value: r#""~/atr-work""#, tail: "", doc: None },
    Part::Line { table: "", key: "repo_path", commented: false, value: r#""~/src/my-repo""#, tail: "", doc: None },
    Part::Line { table: "", key: "repo_default_branch", commented: false, value: r#""main""#, tail: "", doc: None },
    Part::Line { table: "", key: "worktree_branch_prefix", commented: false, value: r#""atr""#, tail: "", doc: None },
    Part::Line { table: "", key: "system_prompt_file", commented: false, value: r#""~/.config/atr/system-prompt.md""#, tail: "", doc: None },
    Part::Line { table: "", key: "cache_hit_warn_threshold", commented: false, value: "0.70", tail: "", doc: None },
    Part::Line { table: "", key: "shell_command_timeout", commented: false, value: r#""15m""#, tail: "", doc: None },
    Part::Line { table: "", key: "task_timeout", commented: false, value: r#""4h""#, tail: "", doc: None },
    Part::Line { table: "", key: "kill_grace", commented: false, value: r#""30s""#, tail: "", doc: None },
    Part::Line { table: "", key: "dry_run", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "", key: "task_key_prefix", commented: false, value: r#""task""#, tail: "", doc: None },
    Part::Line { table: "", key: "max_prompt_bytes", commented: false, value: r#""256k""#, tail: "", doc: None },
    Part::Line { table: "", key: "display_timezone", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Raw(r#"# [ui]
"#),
    Part::Line { table: "ui", key: "timezone", commented: true, value: r#""Asia/Dubai""#, tail: "", doc: None },
    Part::Line { table: "", key: "driver", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Raw(r#"
# Split large GitHub issues into linked child tasks. `auto` only splits when
# the issue is long; set mode = "off" to disable.
[planner]
"#),
    Part::Line { table: "planner", key: "mode", commented: false, value: r#""auto""#, tail: "", doc: None },
    Part::Line { table: "planner", key: "auto_chars", commented: false, value: "4000", tail: "", doc: None },
    Part::Line { table: "planner", key: "max_turns", commented: false, value: "8", tail: "", doc: None },
    Part::Line { table: "planner", key: "max_subtasks", commented: false, value: "8", tail: "", doc: None },
    Part::Raw(r#"
# After a worker finishes, the driver reviews the diff. Off by default.
[review]
"#),
    Part::Line { table: "review", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "review", key: "max_rounds", commented: false, value: "2", tail: "", doc: None },
    Part::Line { table: "review", key: "max_turns", commented: false, value: "15", tail: "", doc: None },
    Part::Raw(r#"
# Optional Grok plugin Stop hook (only when a grok provider has plugin = true).
[plugin]
"#),
    Part::Line { table: "plugin", key: "test_command", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Raw(r#"
# MCP: `atr mcp` is stdio (no token). HTTP is POST /mcp on `listen`.
# HTTP requires a bearer token from token_env or token_file. Never printed.
[mcp]
"#),
    Part::Line { table: "mcp", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "mcp", key: "token_env", commented: false, value: r#""ATR_MCP_TOKEN""#, tail: "", doc: None },
    Part::Line { table: "mcp", key: "token_file", commented: false, value: r#""~/.config/atr/mcp.token""#, tail: "", doc: None },
    Part::Raw(r#"
# Prompt-cache behaviour. Worktree folders stay at a stable path so the
# CLI system prompt (cwd/git) stays cacheable across tasks.
[cache]
"#),
    Part::Line { table: "cache", key: "worktree_pool", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "cache", key: "headline_min_input", commented: false, value: "40000", tail: "", doc: None },
    Part::Line { table: "cache", key: "slot_ignore_untracked", commented: true, value: r#"[".boost", ".boostgraph"]"#, tail: "", doc: None },
    Part::Raw(r#"
# A finished task holding a pool slot with undelivered work gives it up
# after this long; the work is saved under refs/atr/leftover/... first.
# "off" never releases one.
# [worktree]
"#),
    Part::Line { table: "worktree", key: "held_slot_release_after", commented: true, value: r#""24h""#, tail: "", doc: None },
    Part::Line { table: "worktree", key: "held_slot_idle_release", commented: true, value: r#""24h""#, tail: "", doc: None },
    Part::Raw(r#"
[update]
"#),
    Part::Line { table: "update", key: "github_repo", commented: false, value: r#""rimusz/agent-task-runner""#, tail: "", doc: None },
    Part::Raw(r#"
# Optional TUI / ask provider order (bare `atr` / `atr tui` / `atr ask`).
# Empty = global provider list after the session pin and --provider.
# [tui]
"#),
    Part::Line { table: "tui", key: "providers", commented: true, value: r#"["grok", "claude"]"#, tail: "", doc: None },
    Part::Line { table: "tui", key: "theme", commented: true, value: r#""dark""#, tail: r#"            # "dark" (default), "light", or "plain" (NO_COLOR forces "plain"; ATR_TUI_THEME overrides)"#, doc: None },
    Part::Raw(r#"
[handoff]
"#),
    Part::Line { table: "handoff", key: "max_bytes", commented: false, value: "16384", tail: "", doc: None },
    Part::Line { table: "handoff", key: "include_diff", commented: false, value: "true", tail: "", doc: None },
    Part::Raw(r#"
[github]
"#),
    Part::Line { table: "github", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "github", key: "cli", commented: false, value: r#""gh""#, tail: "", doc: None },
    Part::Line { table: "github", key: "repo", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "github", key: "label", commented: false, value: r#""for:atr""#, tail: "", doc: None },
    Part::Line { table: "github", key: "poll_interval", commented: false, value: r#""60s""#, tail: "", doc: None },
    Part::Raw(r#"
# Several repos (optional). `atr config migrate` or `atr repos add` writes these.
# When present, they replace repo_path + [github].repo as the watch list.
# [[repo]]
"#),
    Part::Line { table: "repo", key: "name", commented: true, value: r#""my-repo""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "path", commented: true, value: r#""~/src/my-repo""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "github", commented: true, value: r#""owner/my-repo""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "label", commented: true, value: r#""for:atr""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "repo", key: "branch_prefix", commented: true, value: r#""atr""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "base", commented: true, value: r#""main""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "system_prompt_file", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "repo", key: "max_parallel", commented: true, value: "0", tail: "", doc: None },
    Part::Raw(r#"
# Intake sources. Omit this table to keep today's defaults: GitHub follows
# [github].enabled, MCP/CLI/HTTP always on, Telegram follows [telegram].enabled,
# inbox off. Listing a kind here overrides only that kind.
# [[source]]
"#),
    Part::Line { table: "source", key: "kind", commented: true, value: r#""inbox""#, tail: "", doc: None },
    Part::Line { table: "source", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "source", key: "dir", commented: true, value: r#""~/.local/share/atr/inbox""#, tail: "", doc: None },
    Part::Line { table: "source", key: "poll_interval", commented: true, value: r#""5s""#, tail: "", doc: None },
    Part::Raw(r#"
# Read-only mirror of labelled issues. Never pushes, comments, or notifies.
[shadow]
"#),
    Part::Line { table: "shadow", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "shadow", key: "repo", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "shadow", key: "labels", commented: false, value: "[]", tail: "", doc: None },
    Part::Line { table: "shadow", key: "poll_interval", commented: false, value: r#""60s""#, tail: "", doc: None },
    Part::Line { table: "shadow", key: "max_parallel", commented: false, value: "1", tail: "", doc: None },
    Part::Line { table: "shadow", key: "key_prefix", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "shadow", key: "repo_path", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "shadow", key: "gh_token_env", commented: false, value: r#""ATR_SHADOW_GH_TOKEN""#, tail: "", doc: None },
    Part::Line { table: "shadow", key: "verify_mode", commented: false, value: r#""record""#, tail: "", doc: None },
    Part::Raw(r#"
# After a successful CLI run, execute these in the task worktree.
# Empty `commands` optionally detects package.json scripts and Cargo.toml.
[verify]
"#),
    Part::Line { table: "verify", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "verify", key: "only_listed_repos", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "verify", key: "timeout", commented: false, value: r#""15m""#, tail: "", doc: None },
    Part::Line { table: "verify", key: "max_retries", commented: false, value: "1", tail: "", doc: None },
    Part::Line { table: "verify", key: "no_shell_extra_retries", commented: false, value: "1", tail: "", doc: None },
    Part::Line { table: "verify", key: "commands", commented: false, value: "[]", tail: "", doc: None },
    Part::Line { table: "verify", key: "protect_tests", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "verify", key: "protect_tests_skip_label", commented: false, value: r#""atr:tests-ok""#, tail: "", doc: None },
    Part::Line { table: "verify", key: "test_globs", commented: false, value: r#"["**/*.test.*", "**/*.spec.*", "**/__tests__/**", "tests/**"]"#, tail: "", doc: None },
    Part::Raw(r#"# [[verify.repo]]
"#),
    Part::Line { table: "verify.repo", key: "path", commented: true, value: r#""~/src/my-repo""#, tail: "", doc: None },
    Part::Line { table: "verify.repo", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "verify.repo", key: "commands", commented: true, value: r#"["npm test"]"#, tail: "", doc: None },
    Part::Raw(r#"
# Drop new scratch files and restore unrequested docs edits before verify and
# commit. scope = "no_shell" (default): only providers without a shell
# (OpenCode without allow_shell); "all": every provider.
[scratch]
"#),
    Part::Line { table: "scratch", key: "drop", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "scratch", key: "revert_docs", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "scratch", key: "scope", commented: false, value: r#""no_shell""#, tail: "", doc: None },
    Part::Raw(r#"
[checklist]
"#),
    Part::Line { table: "checklist", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "checklist", key: "max_bytes", commented: false, value: "4096", tail: "", doc: None },
    Part::Raw(r#"
[telegram]
"#),
    Part::Line { table: "telegram", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "telegram", key: "bot_token_env", commented: false, value: r#""ATR_TELEGRAM_TOKEN""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "allowed_chat_ids", commented: false, value: "[]", tail: "", doc: None },
    Part::Line { table: "telegram", key: "allowed_user_ids", commented: false, value: "[]", tail: "", doc: None },
    Part::Line { table: "telegram", key: "events", commented: false, value: "[]", tail: "", doc: None },
    Part::Line { table: "telegram", key: "token_file", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "chat_id_file", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "prefix", commented: false, value: r#""atr:""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "notify_interval", commented: false, value: r#""20s""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "alerts", commented: false, value: r#""all""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "daily_summary", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "host_dir", commented: false, value: r#""~/atr-ops""#, tail: "", doc: None },
    Part::Line { table: "telegram", key: "report_back", commented: true, value: "false", tail: "", doc: None },
    Part::Line { table: "telegram", key: "model_commands", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"# Best-effort deny for Telegram-originated runs and host. Empty rules =
# built-in defaults. wrapper (off) PATH-prepends git/rm/launchctl/sudo shims.
# Not a guarantee — GitHub branch protection is the hard backstop.
# [telegram.deny]
"#),
    Part::Line { table: "telegram.deny", key: "rules", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "telegram.deny", key: "wrapper", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"
# Task-status pings to an Agent Tincan teammate (beside Telegram).
# Optional and off by default (enabled = false). With it off, atr never
# runs tincan, and `atr doctor` shows "tincan disabled".
# Prerequisites: Agent Tincan installed and joined (`tincan join <code> --relay <url>`),
# then `tincan ping <agent>`. Named identity file: wrapper that exports
# TINCAN_CONFIG, set as bin. See docs/TROUBLESHOOTING.md (7b).
# Empty events = finished, failed, needs_attention, stalled, cap_reached,
# review, held, cancelled. Owner: default_agent or [labels.<name>] notify_agent.
# [notify.tincan]
"#),
    Part::Line { table: "notify.tincan", key: "enabled", commented: true, value: "false", tail: "", doc: None },
    Part::Line { table: "notify.tincan", key: "bin", commented: true, value: r#""tincan""#, tail: "", doc: None },
    Part::Line { table: "notify.tincan", key: "default_agent", commented: true, value: r#""app-team""#, tail: "", doc: None },
    Part::Line { table: "notify.tincan", key: "events", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "notify.tincan", key: "timeout", commented: true, value: r#""10s""#, tail: "", doc: None },
    Part::Line { table: "notify.tincan", key: "urgent", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"
# Free-text (not a /command) from an allowed chat. /help lists commands.
[telegram.assistant]
"#),
    Part::Line { table: "telegram.assistant", key: "enabled", commented: false, value: "false", tail: "", doc: None },
    Part::Line { table: "telegram.assistant", key: "provider", commented: false, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "telegram.assistant", key: "timeout", commented: false, value: r#""10m""#, tail: "", doc: None },
    Part::Line { table: "telegram.assistant", key: "session_max_idle", commented: true, value: r#""1h""#, tail: "", doc: None },
    Part::Raw(r#"
# Exception-only task supervision by the assistant (#402). Off by default;
# `/watch on` in a chat turns it on there.
# [telegram.watch]
"#),
    Part::Line { table: "telegram.watch", key: "enabled", commented: true, value: "false", tail: "", doc: None },
    Part::Line { table: "telegram.watch", key: "stuck_after", commented: true, value: r#""2h""#, tail: "", doc: None },
    Part::Line { table: "telegram.watch", key: "quiet_hours", commented: true, value: r#""23:00-07:00""#, tail: "", doc: None },
    Part::Line { table: "telegram.watch", key: "auto_actions", commented: true, value: "[]", tail: r#"            # ["retry_flake"]: one retry per task on an infra flake"#, doc: None },
    Part::Line { table: "telegram.watch", key: "pr_check_interval", commented: true, value: r#""10m""#, tail: "", doc: None },
    Part::Line { table: "telegram.watch", key: "max_turns_per_day", commented: true, value: "20", tail: "", doc: None },
    Part::Raw(r#"
# Read-only web UI on the existing HTTP server (port from `listen`, default 7420).
# Open http://<bind>:7420/ — no buttons, auto-refresh ~5s. Secrets are redacted.
# Default bind is loopback. To view from a phone on Tailscale, set bind to that
# IP (`tailscale ip -4`) and set listen = "<that-ip>:7420".
# On a hub ([hub] enabled) this page is one dashboard for every worker, and
# `atr serve --role worker` serves its own small page there instead (name, up or
# draining, load, slots, what runs now), on the machine itself only, and /status
# for the hub. worker_page = true also keeps this machine's full page on a
# worker, at /machine, on the machine itself only.
[dashboard]
"#),
    Part::Line { table: "dashboard", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "dashboard", key: "bind", commented: false, value: r#""127.0.0.1""#, tail: "", doc: None },
    Part::Line { table: "dashboard", key: "public_url", commented: true, value: r#""https://my-host.my-tailnet.ts.net/""#, tail: "", doc: None },
    Part::Line { table: "dashboard", key: "worker_page", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"
# ---------------------------------------------------------------------------
# Hub and workers (optional, off by default).
#
# A hub is one atr that hands GitHub issues to several atr hosts (the workers)
# and shows one dashboard for all of them. `atr service install` sets a host
# up as two services: the worker reads this file, the hub reads the hub.toml
# beside it. hub.toml has the same format as this file; install writes it
# from this file, so most hosts never write it by hand.
# Guide: docs/hub-and-workers.md. Every key: docs/CONFIG.md, Hub mode.
#
# ---- In hub.toml (the hub's config) ----
#
# Also in hub.toml: the [dashboard] public_url line shown above, with the
# address of the hub's dashboard (the link Telegram /ui sends).
#
# [hub]
"#),
    Part::Line { table: "hub", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "hub", key: "intake_labels", commented: true, value: r#"["atr:go"]"#, tail: "", doc: None },
    Part::Line { table: "hub", key: "coding_labels", commented: true, value: "[]", tail: "              # the whole issue goes to one worker, coding slot", doc: None },
    Part::Line { table: "hub", key: "research_labels", commented: true, value: "[]", tail: "            # needs a free research slot", doc: None },
    Part::Line { table: "hub", key: "review_labels", commented: true, value: "[]", tail: "              # a read-only CLI review and agy review of a pull request", doc: None },
    Part::Line { table: "hub", key: "proof_labels", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "hub", key: "proof_class_label", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "hub", key: "coding_class_label", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "hub", key: "research_class_label", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "hub", key: "review_class_label", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "hub", key: "repos", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "hub", key: "poll_interval", commented: true, value: r#""60s""#, tail: "           # how often the hub looks for new issues", doc: None },
    Part::Line { table: "hub", key: "status_poll_interval", commented: true, value: r#""2m""#, tail: "     # how often it reads each worker's /status", doc: None },
    Part::Line { table: "hub", key: "retry_once", commented: true, value: "true", tail: "               # a failed run is tried once more, on another worker when there is one", doc: None },
    Part::Line { table: "hub", key: "notify_agent", commented: true, value: r#""app-team""#, tail: "          # the Agent Tincan name told when an issue is finished; empty (default) = no end-wake", doc: None },
    Part::Line { table: "hub", key: "review_status_prefix", commented: true, value: r#""atr""#, tail: "        # review lane commit statuses: <prefix>/review-cli, <prefix>/review-agy", doc: None },
    Part::Line { table: "hub", key: "listen_agent", commented: true, value: r#""""#, tail: "               # reserved, not used", doc: None },
    Part::Line { table: "hub", key: "audit_comment", commented: true, value: "false", tail: r#"           # true: a short "assigned to ..." comment on the issue"#, doc: None },
    Part::Line { table: "hub", key: "ack_timeout", commented: true, value: r#""3m""#, tail: "              # a worker must show the task by then, else it moves on; 0 = off", doc: None },
    Part::Line { table: "hub", key: "cycle_max_age", commented: true, value: r#""6h""#, tail: "            # an issue still open after this long is closed as expired; 0 = off", doc: None },
    Part::Line { table: "hub", key: "placement", commented: true, value: "true", tail: "                # check a worker's load and memory before handing it work", doc: None },
    Part::Line { table: "hub", key: "placement_max_load", commented: true, value: "0.85", tail: "       # load limit per core for a worker that reports none", doc: None },
    Part::Line { table: "hub", key: "upgrade_hold", commented: true, value: "false", tail: "            # true: hand no upgrade slot to workers that follow the hub ([upgrade] follow_hub)", doc: None },
    Part::Line { table: "hub", key: "command_token_file", commented: true, value: r#""""#, tail: "         # file with the key a worker's chat bot sends for /drain, /undrain, /hosts, /hub cycles|reassign|reset, and the hub's bot sends with task commands to a worker; empty = off", doc: None },
    Part::Line { table: "hub", key: "assistant_worker", commented: true, value: r#""""#, tail: r#"           # where the hub's chat bot runs the assistant: "local" (or "hub") = in the hub service, a [[worker]] name, "hub-host", or empty = the hub picks a worker and keeps it"#, doc: None },
    Part::Line { table: "hub", key: "assistant_hosts", commented: true, value: "[]", tail: r#"            # chat turn placement order, e.g. ["hub", "least_loaded"] or a [[worker]] name; empty = assistant_worker / the hub's kept pick"#, doc: None },
    Part::Line { table: "hub", key: "assistant_move_after", commented: true, value: r#""60s""#, tail: "    # with assistant_hosts: a turn queued this long on a busy worker moves to an idle one; 0 = never", doc: None },
    Part::Line { table: "hub", key: "pr_watch", commented: true, value: "false", tail: "                # opt-in per-PR watch: queue one same-branch fix on merge conflict or red required check, ping repo owner on quiet items; [[repo]] pr_watch overrides per repo", doc: None },
    Part::Line { table: "hub", key: "pr_watch_interval", commented: true, value: r#""5m""#, tail: "        # how often the hub checks open PRs when pr_watch is on", doc: None },
    Part::Line { table: "hub", key: "pr_watch_quiet_after", commented: true, value: r#""120m""#, tail: "   # send one quiet ping to the repo owner after this long with no activity; 0 = off", doc: None },
    Part::Line { table: "hub", key: "pr_watch_max_tries", commented: true, value: "2", tail: "          # max automatic same-branch fix tries per PR before sending back to the repo owner", doc: None },
    Part::Raw(r#"#
# One block per machine that runs tasks.
# [[worker]]
"#),
    Part::Line { table: "worker", key: "name", commented: true, value: r#""mhost""#, tail: "                   # letters, digits, - or _", doc: None },
    Part::Line { table: "worker", key: "label", commented: true, value: r#""atr:mhost""#, tail: "              # default atr:<name>", doc: None },
    Part::Line { table: "worker", key: "status_url", commented: true, value: r#""http://127.0.0.1:7420/status""#, tail: "", doc: None },
    Part::Line { table: "worker", key: "local", commented: true, value: "false", tail: "                   # true only when hub and worker are one process (--role both)", doc: None },
    Part::Line { table: "worker", key: "capabilities", commented: true, value: r#"["ios", "android"]"#, tail: "  # omitted or [] = both", doc: None },
    Part::Line { table: "worker", key: "preferred_capabilities", commented: true, value: "[]", tail: r#"     # soft: e.g. ["ios"] takes ios first when free; others still fall back"#, doc: None },
    Part::Line { table: "worker", key: "proof", commented: true, value: "true", tail: "                    # false: coding-only, never an ios/android proof lane (leave capabilities out)", doc: None },
    Part::Line { table: "worker", key: "daytime_only", commented: true, value: "false", tail: "            # true: gets work only inside `window`", doc: None },
    Part::Line { table: "worker", key: "window", commented: true, value: r#""""#, tail: r#"                     # "HH:MM-HH:MM"; default 08:00-20:00. Zone is `timezone`, or the display timezone"#, doc: None },
    Part::Line { table: "worker", key: "timezone", commented: true, value: r#""""#, tail: "                   # IANA zone for `window` (empty = display_timezone)", doc: None },
    Part::Line { table: "worker", key: "weekends", commented: true, value: "true", tail: "                 # false: no new lanes on Saturday or Sunday (UTC)", doc: None },
    Part::Line { table: "worker", key: "aliases", commented: true, value: "[]", tail: r#"                    # other names for drain and undrain, such as "macbook""#, doc: None },
    Part::Line { table: "worker", key: "runner_lock", commented: true, value: "false", tail: "             # true: busy while that host's runner lock is held", doc: None },
    Part::Line { table: "worker", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "worker", key: "drain", commented: true, value: "false", tail: "                   # true: no new work, running work finishes (atr worker drain)", doc: None },
    Part::Line { table: "worker", key: "hold", commented: true, value: "false", tail: "                    # operator hold; a window or weekend rule does not clear it", doc: None },
    Part::Raw(r#"#
# [[worker]]
"#),
    Part::Line { table: "worker", key: "name", commented: true, value: r#""m1""#, tail: "", doc: Some("") },
    Part::Line { table: "worker", key: "status_url", commented: true, value: r#""https://m1.my-tailnet.ts.net/status""#, tail: "", doc: Some("") },
    Part::Raw(r#"#
# Keep a repo, or a kind of work, on named workers. No entry = every worker.
# [hub.allowed_workers]
# "owner/my-repo" = ["mhost", "m1"]
"#),
    Part::Line { table: "hub.allowed_workers", key: "coding", commented: true, value: r#"["mhost"]"#, tail: "               # coding, proof, research or review", doc: None },
    Part::Raw(r#"#
# Who gets the end-wake of a review (review_labels): the GitHub login that
# opened the pull request -> its Tincan agent. Anyone else: notify_agent.
# [hub.author_agents]
# "my-bot" = "codex-win"
#
# What one task is expected to use, for the load check. Defaults shown.
# [hub.cost.coding]
"#),
    Part::Line { table: "hub.cost.coding", key: "cores", commented: true, value: "4.0", tail: "", doc: None },
    Part::Line { table: "hub.cost.coding", key: "memory_mb", commented: true, value: "4096", tail: "", doc: None },
    Part::Raw(r#"# [hub.cost.proof]
"#),
    Part::Line { table: "hub.cost.proof", key: "cores", commented: true, value: "3.0", tail: "", doc: None },
    Part::Line { table: "hub.cost.proof", key: "memory_mb", commented: true, value: "6144", tail: "", doc: None },
    Part::Raw(r#"# [hub.cost.research]
"#),
    Part::Line { table: "hub.cost.research", key: "cores", commented: true, value: "0.5", tail: "", doc: None },
    Part::Line { table: "hub.cost.research", key: "memory_mb", commented: true, value: "512", tail: "", doc: None },
    Part::Raw(r#"#
# Picks the provider by how hard a task looks. Follows [hub] enabled.
# [hub.router]
"#),
    Part::Line { table: "hub.router", key: "enabled", commented: true, value: "true", tail: "", doc: None },
    Part::Line { table: "hub.router", key: "spark_provider", commented: true, value: r#""spark""#, tail: "        # tried first for easy tasks", doc: None },
    Part::Line { table: "hub.router", key: "quota_threshold", commented: true, value: "0.90", tail: "          # skip a provider this far into its quota", doc: None },
    Part::Line { table: "hub.router", key: "easy_labels", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "hub.router", key: "normal_labels", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "hub.router", key: "hard_labels", commented: true, value: "[]", tail: "", doc: None },
    Part::Raw(r#"# [hub.router.tiers]
"#),
    Part::Line { table: "hub.router.tiers", key: "easy", commented: true, value: r#"["spark"]"#, tail: "", doc: None },
    Part::Line { table: "hub.router.tiers", key: "normal", commented: true, value: "[]", tail: "", doc: None },
    Part::Line { table: "hub.router.tiers", key: "hard", commented: true, value: "[]", tail: "", doc: None },
    Part::Raw(r#"#
# One copy of the provider lists and the repo list for all machines. The hub
# publishes it (serve), the workers read it (hub_url). Never both in one file.
# [shared_config]
"#),
    Part::Line { table: "shared_config", key: "serve", commented: true, value: "true", tail: "", doc: None },
    Part::Raw(r#"#
# ---- In this file (a worker's config) ----
#
# Tell the hub at once when a task is queued, starts or ends, plus a regular
# "still here". Off unless hub_url is set. `atr service install` fills this
# in on a host that also runs the hub.
# [hub_report]
"#),
    Part::Line { table: "hub_report", key: "hub_url", commented: true, value: r#""http://127.0.0.1:7421""#, tail: "   # the hub's address; on another machine its https://...ts.net address", doc: None },
    Part::Line { table: "hub_report", key: "worker", commented: true, value: r#""mhost""#, tail: "                     # this machine's [[worker]] name in hub.toml", doc: None },
    Part::Line { table: "hub_report", key: "heartbeat_interval", commented: true, value: r#""30s""#, tail: "          # 5s to 10m", doc: None },
    Part::Line { table: "hub_report", key: "command_token_file", commented: true, value: r#""""#, tail: "             # same key as the hub's [hub] command_token_file: chat /drain, /undrain, /hosts, /hub cycles|reassign|reset go to the hub, a bot in the hub service hands task commands and assistant chat here, and reports carry it", doc: None },
    Part::Line { table: "hub_report", key: "trust_plain_http", commented: true, value: "false", tail: "            # true = act on the hub's cancels, drain and upgrade slot over a plain-http hub_url to another host; only on a network that already encrypts between hosts", doc: None },
    Part::Raw(r#"#
# Opt-in per-worker checks for macOS prompts waiting on a human (text only;
# no screen capture) and daily CLI login health. Both default to off and
# report to the hub over [hub_report]; only the hub sends chat alerts.
# [prompt_alert]
"#),
    Part::Line { table: "prompt_alert", key: "enabled", commented: true, value: "false", tail: "                     # macOS workers only; ignored on non-macOS", doc: None },
    Part::Line { table: "prompt_alert", key: "interval", commented: true, value: r#""5m""#, tail: "                     # 1m to 1h", doc: None },
    Part::Line { table: "prompt_alert", key: "login_check", commented: true, value: "false", tail: "                 # daily CLI login health check (macOS and Linux)", doc: None },
    Part::Line { table: "prompt_alert", key: "login_interval", commented: true, value: r#""24h""#, tail: "              # 1m to 7d", doc: None },
    Part::Line { table: "prompt_alert", key: "login_warn_before", commented: true, value: r#""72h""#, tail: "           # 1h to 30d; report logins expiring within this window", doc: None },
    Part::Raw(r#"#
# Upgrade this worker to the hub's exact atr version by itself, when idle,
# one worker at a time (needs [hub_report] hub_url). Off by default.
# [upgrade]
"#),
    Part::Line { table: "upgrade", key: "follow_hub", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"#
# Take the provider lists and the repo list from the hub (see above).
# [shared_config]
"#),
    Part::Line { table: "shared_config", key: "hub_url", commented: true, value: r#""http://127.0.0.1:7421""#, tail: "", doc: None },
    Part::Line { table: "shared_config", key: "worker", commented: true, value: r#""mhost""#, tail: "                 # also take this machine's labels from the hub", doc: None },
    Part::Line { table: "shared_config", key: "poll_interval", commented: true, value: r#""60s""#, tail: "", doc: None },
    Part::Raw(r#"# ---------------------------------------------------------------------------

[log]
"#),
    Part::Line { table: "log", key: "path", commented: false, value: r#""~/.local/share/atr/atr.log""#, tail: "", doc: None },
    Part::Line { table: "log", key: "max_bytes", commented: false, value: r#""5m""#, tail: "", doc: None },
    Part::Line { table: "log", key: "keep", commented: false, value: "5", tail: "", doc: None },
    Part::Raw(r#"
# Transient provider errors (capacity, 429 without a parsed reset, 5xx,
# 408 / request timeout, dropped stream). Lasting errors (auth, invalid
# args, quota with a known reset, task logic) are not retried here.
# Attempt count and next-at live in state.db so a serve restart keeps
# the schedule.
[retry]
"#),
    Part::Line { table: "retry", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "retry", key: "max_attempts", commented: false, value: "4", tail: "", doc: None },
    Part::Line { table: "retry", key: "backoff", commented: false, value: r#"["1m", "2m", "4m", "8m"]"#, tail: "", doc: None },
    Part::Raw(r#"
# After `atr serve` restarts, re-queue a genuine in-flight turn (process
# gone, worktree still there) once, with a recovery note. That resume is
# the one automatic re-queue; a second death is needs_attention via
# [selfheal]. `resume = false` keeps the old fail-on-restart behaviour.
[restart]
"#),
    Part::Line { table: "restart", key: "resume", commented: false, value: "true", tail: "", doc: None },
    Part::Raw(r#"
# Reap dead running tasks once, settle sealed summary.md, prune stale
# worktrees/slots/lock files, write ~/.local/state/atr/health.json.
# ON by default. `atr selfheal status` shows recent actions.
[selfheal]
"#),
    Part::Line { table: "selfheal", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "reap", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "settle", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "cleanup", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "check", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "interval", commented: false, value: r#""30s""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "check_interval", commented: false, value: r#""5m""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "stuck_timeout", commented: false, value: r#""10m""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "artifact_age", commented: false, value: r#""14d""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "slot_grace", commented: false, value: r#""2m""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "disk_min_mb", commented: false, value: "512", tail: "", doc: None },
    Part::Line { table: "selfheal", key: "health_dir", commented: false, value: r#""~/.local/state/atr""#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "lock_files", commented: false, value: r#"["~/.local/state/m1-runner.lock"]"#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "prune_dirs", commented: true, value: r#"["~/.local/share/atr/evidence"]"#, tail: "", doc: None },
    Part::Line { table: "selfheal", key: "summary_names", commented: false, value: r#"["summary.md"]"#, tail: "", doc: None },
    Part::Raw(r#"
"#),
    Part::Line { table: "", key: "overflow_on_cap", commented: true, value: "false", tail: "", doc: None },
    Part::Raw(r#"# [labels.proof]
"#),
    Part::Line { table: "labels.<name>", key: "run_timeout", commented: true, value: r#""3h""#, tail: "", doc: None },
    Part::Line { table: "labels.<name>", key: "stall_resumes", commented: true, value: "4", tail: "", doc: None },
    Part::Line { table: "labels.<name>", key: "notify_agent", commented: true, value: r#""app-team""#, tail: "", doc: None },
    Part::Raw(r#"
# Host CPU/memory gate before starting a new task. While over the limit,
# work stays queued. Starts are one at a time with `settle` between them.
# `max_load` is 1-minute load / cores (`0` ignores CPU). `min_memory_mb = 0`
# ignores memory. `enabled = false` turns the gate off.
[host]
"#),
    Part::Line { table: "host", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "host", key: "max_load", commented: false, value: "0.85", tail: "", doc: None },
    Part::Line { table: "host", key: "min_memory_mb", commented: false, value: "512", tail: "", doc: None },
    Part::Line { table: "host", key: "settle", commented: false, value: r#""30s""#, tail: "", doc: None },
    Part::Line { table: "host", key: "max_total", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "max_testing", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "max_coding", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "max_research", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "max_heavy", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "adaptive", commented: true, value: "false", tail: "", doc: None },
    Part::Line { table: "host", key: "max_total_adaptive", commented: true, value: "0", tail: "", doc: None },
    Part::Line { table: "host", key: "adaptive_max_load", commented: true, value: "0.5", tail: "", doc: None },
    Part::Line { table: "host", key: "adaptive_min_available_pct", commented: true, value: "30", tail: "", doc: None },
    Part::Raw(r#"
[gc]
"#),
    Part::Line { table: "gc", key: "daily", commented: false, value: r#""03:00""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "on_task_end", commented: false, value: r#""delivered""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "worktree_retention", commented: false, value: r#""14d""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "shadow_min_age", commented: false, value: r#""7d""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "pool_idle_days", commented: false, value: "7", tail: "", doc: None },
    Part::Line { table: "gc", key: "pool_clean", commented: false, value: r#"["target"]"#, tail: "", doc: None },
    Part::Line { table: "gc", key: "pool_git_gc", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "gc", key: "min_free_gb", commented: false, value: "0", tail: "", doc: None },
    Part::Line { table: "gc", key: "warn_size_gb", commented: false, value: "20", tail: "", doc: None },
    Part::Line { table: "gc", key: "event_retention", commented: false, value: r#""30d""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "run_retention", commented: false, value: r#""30d""#, tail: "", doc: None },
    Part::Line { table: "gc", key: "session_files", commented: false, value: "false", tail: "", doc: None },
    Part::Raw(r#"
# Tried top to bottom. Extra parallel work spills to the next provider.

# Built-in OpenCode presets (no [[preset]] needed):
#   kimi, qwen, glm, deepseek, minimax, mimo  → ask for the API key
#   ollama, spark                             → local URL + model
# `atr providers add kimi` writes the key to shadow.env (never config),
# fills ~/.config/opencode/opencode.json (base URL + {env:VAR}), and a
# minimal block: name / kind=opencode / preset / optional model.
# Claude, Codex, Cursor, Grok, and Gemini stay on their own CLIs.
# Custom names can still use a [[preset]] (kind + model only; no keys).

[[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: false, value: r#""claude""#, tail: "", doc: None },
    Part::Line { table: "provider", key: "kind", commented: false, value: r#""claude""#, tail: "", doc: None },
    Part::Line { table: "provider", key: "enabled", commented: false, value: "true", tail: "", doc: None },
    Part::Line { table: "provider", key: "cache_window", commented: true, value: r#""5m""#, tail: "            # Claude default; others default 60m", doc: None },
    Part::Line { table: "provider", key: "system_prompt_flag", commented: true, value: r#""--append-system-prompt-file""#, tail: "", doc: None },
    Part::Line { table: "provider", key: "keep_alive", commented: true, value: r#""24h""#, tail: "             # Ollama/OpenCode only", doc: None },
    Part::Line { table: "provider", key: "keepwarm", commented: true, value: r#""off""#, tail: r#"               # Claude only. "50m": ping a throwaway fork of an idle,"#, doc: None },
    Part::Line { table: "provider", key: "keepwarm_max_pings", commented: true, value: "3", tail: "         # per idle stretch; keepwarm_min_tokens = 50000", doc: None },
    Part::Raw(r#"
[[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: false, value: r#""grok""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: false, value: r#""grok""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "enabled", commented: false, value: "true", tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "plugin", commented: true, value: "true", tail: "  # grok agent --plugin-dir … stdio (never ~/.grok)", doc: None },
    Part::Raw(r#"
[[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: false, value: r#""cursor""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: false, value: r#""cursor""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "enabled", commented: false, value: "true", tail: "", doc: Some("") },
    Part::Raw(r#"
[[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: false, value: r#""codex""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: false, value: r#""codex""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "enabled", commented: false, value: "true", tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "config_overrides", commented: true, value: r#"["model_provider=\"openai\""]"#, tail: "", doc: None },
    Part::Raw(r#"
# [[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: true, value: r#""agy""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: true, value: r#""agy""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "enabled", commented: true, value: "true", tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "fallback_models", commented: true, value: r#"["claude-sonnet-5-5-medium", "claude-opus-5-5-medium"]"#, tail: "", doc: None },
    Part::Raw(r#"
# [[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: true, value: r#""gemini""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: true, value: r#""gemini""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "enabled", commented: true, value: "true", tail: "", doc: Some("") },
    Part::Raw(r#"# # Legacy Gemini CLI (`gemini`): Code Assist / paid key. Personal Google
# # accounts should use kind = "agy". --output-format stream-json,
# # --approval-mode yolo, --skip-trust, prompt on stdin.

"#),
    Part::Line { table: "provider", key: "name", commented: true, value: r#""spark""#, tail: "", doc: Some("OpenCode spark (atr providers add spark):") },
    Part::Line { table: "provider", key: "kind", commented: true, value: r#""opencode""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "preset", commented: true, value: r#""spark""#, tail: "", doc: None },
    Part::Line { table: "provider", key: "model", commented: true, value: r#""spark/deepseek-v4-flash-0731""#, tail: "", doc: None },
    Part::Raw(r#"#
# Older Spark-via-Codex path still works:
# [[provider]]
"#),
    Part::Line { table: "provider", key: "name", commented: true, value: r#""spark""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "kind", commented: true, value: r#""codex""#, tail: "", doc: Some("") },
    Part::Line { table: "provider", key: "config_overrides", commented: true, value: r#"["model_provider=\"openai\""]"#, tail: "", doc: Some("") },
    Part::Raw(r#"
# Optional rolling windows. Skip *new* tasks when a window is at threshold.
# [[provider.quota]]
"#),
    Part::Line { table: "provider.quota", key: "window", commented: true, value: r#""5h""#, tail: "", doc: None },
    Part::Line { table: "provider.quota", key: "budget", commented: true, value: "50", tail: "", doc: None },
    Part::Line { table: "provider.quota", key: "unit", commented: true, value: r#""usd""#, tail: "", doc: None },
    Part::Line { table: "provider.quota", key: "threshold", commented: true, value: "0.85", tail: "", doc: None },
    Part::Raw(r#"
# App proof scope: the repo whose proof lanes get the Dev Client loop-flow
# scope and a standing approval note. Empty = none.
# [proof]
"#),
    Part::Line { table: "proof", key: "app_repos", commented: true, value: r#"["my-app"]"#, tail: "", doc: None },
    Part::Line { table: "proof", key: "standing_approval", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "proof", key: "scope_file", commented: true, value: r#""""#, tail: "                     # used when the repo has no file of its own; empty = the built-in example", doc: None },
    Part::Line { table: "proof", key: "simulator_idle_shutdown_minutes", commented: true, value: "20", tail: "  # shut down the iOS simulators atr booted after this long with no iOS lane; 0 = never", doc: None },
    Part::Line { table: "proof", key: "emulator_idle_shutdown_minutes", commented: true, value: "20", tail: "   # stop the Android emulators atr started after this long with no Android lane; 0 = never", doc: None },
    Part::Line { table: "proof", key: "loop_count_fast", commented: true, value: "0", tail: "          # loops when one loop takes loop_minutes_threshold minutes or less; 0 = the scope file's loop_count", doc: None },
    Part::Line { table: "proof", key: "loop_count_slow", commented: true, value: "3", tail: "          # loops when one loop takes longer", doc: None },
    Part::Line { table: "proof", key: "loop_minutes_threshold", commented: true, value: "10", tail: "  # 0 = always loop_count_fast", doc: None },
    Part::Raw(r#"# [proof.repo.my-app]          # per app repo; every key is off when unset
"#),
    Part::Line { table: "proof.repo.<name>", key: "config_only_globs", commented: true, value: "[]", tail: "       # a diff of only these paths loops config_only_loop_flows", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "config_only_loop_flows", commented: true, value: "[]", tail: "  # the smoke subset for such a diff", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "carry_over", commented: true, value: "false", tail: "           # a retry on the same head and Dev Client build skips flow runs that passed", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "preflight", commented: true, value: "false", tail: "            # check simulator/emulator, env file and Dev Client before a proof lane starts", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "env_file", commented: true, value: r#""""#, tail: "                # absolute, or relative to the repo checkout", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "ios_bundle_id", commented: true, value: r#""""#, tail: "", doc: None },
    Part::Line { table: "proof.repo.<name>", key: "android_package", commented: true, value: r#""""#, tail: "", doc: None },
];
