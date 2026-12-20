mod cli_http;

use anyhow::{bail, Context, Result};
use atr::{app, config::default_config_path, load_config, Shared, SubmitOutcome, EX_TEMPFAIL};
use clap::{Args, Parser, Subcommand};
use cli_http::{
    http_cancel, http_create, http_post_json, http_submit, HttpCreateReq, HttpSubmitReq, PostErr,
};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "atr",
    version = atr::VERSION,
    about = "Agent task runner for official CLI subscriptions",
    after_help = COMMAND_AREAS
)]
struct Cli {
    #[arg(long, global = true, env = "ATR_CONFIG")]
    config: Option<PathBuf>,
    /// Open a state db that a newer atr wrote, read-only. Only for `atr
    /// doctor` and the commands that only read (status, tasks, usage, logs,
    /// slots, `hub cycles`, `worker list`); without it they refuse such a db
    /// like every other command.
    #[arg(long, global = true)]
    allow_newer_db: bool,
    /// Session flags for a bare `atr` (same as `atr tui`). `atr tui` and
    /// `atr ask` have their own copy. Passing these with another command
    /// is an error.
    #[command(flatten)]
    sess: CliSessionArgs,
    /// Print the full error chain. Without this, a failure is one line.
    /// Put it before the command: `atr --verbose <command>`.
    #[arg(long)]
    verbose: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Write config, prompt, and launcher. On a terminal, asks before installing
    /// the user service. Ends with the config path and `atr add` for a first task.
    #[command(after_help = INIT_EXAMPLES)]
    Init {
        /// Non-interactive. Enables every signed-in CLI, writes an MCP token,
        /// installs the user service when this is the default config, and skips
        /// Telegram, the issue template, and extra repo questions. Without a
        /// terminal, pass this or init stops instead of guessing.
        #[arg(long)]
        yes: bool,
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
        /// Write files but do not load launchd/systemd.
        #[arg(long)]
        no_service: bool,
        /// Replace a loaded user service, or install one for a non-default config.
        #[arg(long)]
        force_service: bool,
    },
    /// Run the local HTTP server, scheduler, and GitHub poller.
    /// Run the daemon. `--role hub` runs only the hub control loop (no tasks);
    /// `--role worker` runs tasks without the hub loop; default `both`.
    Serve {
        #[arg(long, value_enum, env = "ATR_ROLE", default_value = "both")]
        role: app::Role,
        /// Hub only, one-off: adopt the tasks the workers already show
        /// (and wake for them) instead of recording them as history.
        #[arg(long)]
        import_history: bool,
    },
    /// MCP server on stdio (local agents). HTTP is POST /mcp on `atr serve`.
    Mcp,
    /// Enqueue a message for a task key (queued if the task is already running).
    /// The message is the second argument, `--body`, `--body-file`, or stdin.
    /// Exit 75 when the message waits behind a live run.
    #[command(after_help = SUBMIT_EXAMPLES)]
    Submit {
        key: String,
        /// The message text (`-` reads stdin). Same as `--body`.
        #[arg(conflicts_with_all = ["body", "body_file"])]
        message: Option<String>,
        /// The message text. Give exactly one of MESSAGE, `--body` or
        /// `--body-file`; with none, atr reads piped stdin.
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        /// Read the message text from this file (UTF-8).
        #[arg(long)]
        body_file: Option<PathBuf>,
        /// Who submitted this message (cli, github, telegram, …).
        #[arg(long, default_value = "cli")]
        source: String,
        /// Git worktree source repo (default: config repo_path).
        #[arg(long)]
        repo: Option<String>,
        /// Linked GitHub issue number, if any.
        #[arg(long)]
        issue: Option<i64>,
        /// Mark the task as shadow (local only; no GitHub writes or notifications).
        #[arg(long)]
        shadow: bool,
        /// Allow verify to use the agent's test-file edits (`[verify] protect_tests`).
        #[arg(long)]
        tests_ok: bool,
        /// If the task is mid-turn, stop that turn and resume the same session
        /// with this message, then the unfinished task (no-op for providers
        /// that cannot resume: the message just waits).
        #[arg(long)]
        interrupt: bool,
        /// Verification/proof: success with no file changes is done (`checked`), not no-op.
        #[arg(long)]
        check_only: bool,
        /// Labels for `[labels.<name>]` overrides (comma-separated).
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        /// Per-task run wall-clock cap (`90m`, `3h`). Empty = inherit.
        #[arg(long, value_name = "DUR")]
        run_timeout: Option<String>,
        /// Per-task same-session resume budget after a cap or stall.
        #[arg(long, value_name = "N")]
        stall_resumes: Option<u32>,
        /// Overflow to another provider when the run cap is exhausted.
        #[arg(long, value_name = "BOOL")]
        overflow_on_cap: Option<bool>,
        /// Extra directory whose recent file writes count as heartbeat liveness (repeatable).
        #[arg(long = "liveness-path", value_name = "PATH")]
        liveness_paths: Vec<String>,
    },
    /// Swarm awareness: message one running task on the same repo (or all of
    /// them with --all) from a running task. Queued for the recipient's next
    /// turn; never interrupts. Needs `[swarm_awareness] enabled = true`.
    Message {
        /// Recipient task key (omit with --all).
        to: Option<String>,
        /// Send to every running task on the sender's repo.
        #[arg(long)]
        all: bool,
        /// Sender task key (default: $ATR_TASK_KEY, set inside every run).
        #[arg(long, env = "ATR_TASK_KEY")]
        from: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        body_file: Option<PathBuf>,
    },
    /// Enqueue a generic task (prompt + optional workspace). No issue number.
    /// Exit 75 when the task is queued behind a live run.
    #[command(after_help = ADD_EXAMPLES)]
    Add {
        /// Prompt text (or use --body / --body-file / stdin).
        prompt: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        body_file: Option<PathBuf>,
        /// Local directory workspace (edit in place; stay inside).
        #[arg(long, conflicts_with = "repo")]
        dir: Option<PathBuf>,
        /// Git repository workspace (worktree / branch). Name, owner/name, or path.
        #[arg(long)]
        repo: Option<String>,
        /// reply (default), pr, issue-comment, branch, patch, text, webhook, triage.
        /// An existing --key keeps its own output unless this is given.
        #[arg(long)]
        output: Option<CliOutput>,
        #[arg(long)]
        webhook: Option<String>,
        #[arg(long)]
        patch: Option<PathBuf>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        /// Model id for --provider. Pins the task strictly to that provider
        /// (no fallback or failover); --provider alone stays a soft preference.
        #[arg(long, requires = "provider")]
        model: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// Required provider capabilities: browser, desktop (comma-separated or repeated).
        #[arg(long, value_delimiter = ',')]
        needs: Vec<String>,
        /// Task keys that must succeed before this one starts.
        #[arg(long, value_delimiter = ',')]
        after: Vec<String>,
        /// Run on two providers (e.g. grok,claude) and keep the arm that passes
        /// verify with the smallest diff. Needs --repo and verify commands.
        #[arg(long, conflicts_with_all = ["provider", "dir", "needs"])]
        compare: Option<String>,
        /// Verification/proof: success with no file changes is done (`checked`), not no-op.
        #[arg(long)]
        check_only: bool,
        /// Labels for `[labels.<name>]` overrides (comma-separated).
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        /// Per-task run wall-clock cap (`90m`, `3h`). Empty = inherit.
        #[arg(long, value_name = "DUR")]
        run_timeout: Option<String>,
        /// Per-task same-session resume budget after a cap or stall.
        #[arg(long, value_name = "N")]
        stall_resumes: Option<u32>,
        /// Overflow to another provider when the run cap is exhausted.
        #[arg(long, value_name = "BOOL")]
        overflow_on_cap: Option<bool>,
        /// Touched Dev Client flows for an app proof lane
        /// (`--loop-flows customer.smoke,provider.smoke`).
        /// Comma-separated ids; whitespace is trimmed, empty entries are
        /// dropped, order is kept, duplicates are dropped. Unknown or empty
        /// tokens are an error and the task is not started. On a task that
        /// is not an app proof lane the list is stored and ignored. A brief
        /// line `loop-flows:` is used only when this flag is absent.
        #[arg(long, value_name = "FLOWS")]
        loop_flows: Option<String>,
        /// Pull request number used to derive touched flows when
        /// `--loop-flows` and a brief `loop-flows:` line are both absent.
        #[arg(long, value_name = "N")]
        pr: Option<u64>,
        /// Extra directory whose recent file writes count as heartbeat liveness (repeatable).
        #[arg(long = "liveness-path", value_name = "PATH")]
        liveness_paths: Vec<String>,
        /// Commit on this existing branch of origin and push to it (an open
        /// pull request of the branch is updated), instead of a new
        /// `<prefix>/<key>` branch. Needs --repo; output defaults to `branch`.
        #[arg(
            long,
            value_name = "NAME",
            requires = "repo",
            conflicts_with = "compare"
        )]
        branch: Option<String>,
        /// With --branch and --output pr: open a pull request against this
        /// base when the branch has none.
        #[arg(long, value_name = "BRANCH", requires = "branch")]
        base: Option<String>,
    },
    /// One-shot in-process turn for CI and scripts (`atr serve` is not required).
    /// Never opens the interactive TUI.
    Ask {
        /// Prompt to run. Required — missing or empty is an error, not a REPL.
        prompt: String,
        #[command(flatten)]
        sess: CliSessionArgs,
    },
    /// Interactive terminal session (in-process; `atr serve` is not required).
    /// With a prompt argument, run one turn, print the answer, and exit.
    Tui {
        /// One-shot prompt. Omit for the interactive transcript + status footer.
        prompt: Option<String>,
        #[command(flatten)]
        sess: CliSessionArgs,
    },
    /// Show providers, inflight tasks, and grouped task health.
    #[command(after_help = STATUS_EXAMPLES)]
    Status {
        /// Print the machine-readable JSON snapshot.
        #[arg(long)]
        json: bool,
        /// Limit tasks to this watch repo (name, owner/name, or path).
        #[arg(long)]
        repo: Option<String>,
        /// Only the failing section (failed, needs_attention, cancelled).
        #[arg(long)]
        failed: bool,
        /// Only running tasks.
        #[arg(long)]
        running: bool,
        /// Only waiting tasks (queued + held).
        #[arg(long)]
        waiting: bool,
        /// Only done tasks (idle parked sessions + done).
        #[arg(long)]
        done: bool,
        /// Drop tasks whose updated is older than now minus this duration (`7d`, `48h`).
        #[arg(long, value_name = "DUR", value_parser = parse_cli_duration)]
        since: Option<std::time::Duration>,
        /// Cap each shown section at N (0 means no rows; counts still print).
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Reprint the human view every SECS (default 2) until stdin closes or Ctrl-C.
        #[arg(
            long,
            value_name = "SECS",
            num_args = 0..=1,
            default_missing_value = "2",
            conflicts_with = "json"
        )]
        watch: Option<u64>,
        /// Include role=reflect tasks and lift the done/waiting caps.
        #[arg(long)]
        all: bool,
        /// Exit 1 when a shown failing section is non-empty.
        #[arg(long)]
        check: bool,
    },
    /// List or edit watched git repos (preserves comments; SIGHUP the daemon).
    Repos {
        #[command(subcommand)]
        cmd: Option<ReposCmd>,
    },
    /// List or edit the hub's [[worker]] list (preserves comments; SIGHUP the daemon).
    Worker {
        #[command(subcommand)]
        cmd: Option<WorkerCmd>,
    },
    /// Inspect or reset hub cycles (hub mode; see docs/HUB.md).
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
    /// Convert shorthand repo_path + [github].repo into [[repo]] (never automatic).
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// List or edit providers (preserves comments; SIGHUP the daemon).
    Providers {
        #[command(subcommand)]
        cmd: Option<ProvidersCmd>,
    },
    /// Show or set the driver (planning/review provider).
    Driver {
        #[command(subcommand)]
        cmd: Option<DriverCmd>,
    },
    /// List tasks, show one, or remove finished ones.
    #[command(subcommand_negates_reqs = true, after_help = TASKS_EXAMPLES)]
    Tasks {
        #[command(subcommand)]
        cmd: Option<TasksCmd>,
        /// Task key (omit to list).
        key: Option<String>,
        /// Include per-run handoff.
        #[arg(long)]
        verbose: bool,
        /// Limit the list to this watch repo (name, owner/name, or path).
        #[arg(long)]
        repo: Option<String>,
    },
    /// Per-provider and per-day usage, including cache-hit ratio and token savings.
    Usage {
        /// Another number of days, ending today (`--period` is the usual way).
        #[arg(long, hide = true)]
        days: Option<u32>,
        #[arg(long, help = atr::period::cli_help())]
        period: Option<String>,
        /// Inclusive start date (`YYYY-MM-DD`); requires `--to`.
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date (`YYYY-MM-DD`); requires `--from`.
        #[arg(long)]
        to: Option<String>,
        /// Group rows by `provider` or `day`.
        #[arg(long, value_enum, default_value = "day")]
        by: UsageBy,
        /// Limit usage to this watch repo (name, owner/name, or path).
        #[arg(long)]
        repo: Option<String>,
        /// Vendor plan meters (read-only). Ignores --by/--period.
        #[arg(long)]
        plan: bool,
        /// With --plan, print JSON. Without --plan this is an error.
        #[arg(long)]
        json: bool,
    },
    /// One ok/warn/FAIL line per check. Missing config: offers `atr init` on a TTY.
    #[command(after_help = DOCTOR_EXAMPLES)]
    Doctor {
        /// Render two prompts per provider and assert the cache prefix is stable.
        #[arg(long)]
        cache: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
        /// Live round trip per provider: reply with a code word, then resume
        /// the same session and recall it. Spends two model turns each; no
        /// tasks or state are touched.
        #[arg(long)]
        probe: bool,
        /// Only probe this provider (repeatable). Default: every enabled one.
        #[arg(long = "provider", value_name = "NAME", requires = "probe")]
        probe_providers: Vec<String>,
        /// Per-turn timeout for --probe (e.g. 90s, 3m).
        #[arg(long, default_value = "120s", requires = "probe")]
        probe_timeout: String,
        /// Show the last self-check sweep (stuck work found, fixed, alerted)
        /// and probe the serve listener, instead of the full doctor.
        #[arg(long, conflicts_with_all = ["cache", "probe"])]
        live: bool,
    },
    /// Self-heal reaper, sealed-summary settle, cleanup, and health file.
    Selfheal {
        #[command(subcommand)]
        cmd: SelfhealCmd,
    },
    /// Prune old worktrees, events, runs, and (opt-in) task rows or CLI session files.
    Gc {
        /// Show what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Remove dirty worktrees too.
        #[arg(long)]
        force: bool,
        /// Override worktree retention for this run (`7d`, `48h`).
        #[arg(long, value_name = "DUR")]
        older_than: Option<String>,
        /// Override event and run retention for this run (`7d`, `48h`).
        #[arg(long, value_name = "DUR")]
        history_older_than: Option<String>,
        /// Also delete finished, failed, or cancelled task rows (and their history).
        #[arg(long)]
        tasks: bool,
        /// Limit `--tasks` to this repo path.
        #[arg(long, requires = "tasks")]
        repo: Option<String>,
        /// Limit `--tasks` to `failed` (failed|cancelled) or `done` (waiting|done).
        #[arg(long, requires = "tasks", value_parser = ["failed", "done"])]
        status: Option<String>,
    },
    /// Worktree pool slots in use, and the finished tasks still holding one.
    Slots {
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: Option<SlotsCmd>,
    },
    /// Cancel a task. A live run is only killed with --force.
    Cancel {
        key: String,
        #[arg(long)]
        force: bool,
    },
    /// Re-queue a finished, failed or cancelled task as a fresh attempt (same as
    /// Telegram /retry): last prompt is unconsumed, wall clock restarts,
    /// provider re-picked from config.
    Retry { key: String },
    /// Repair a stored task (`atr repair output <key>`).
    Repair {
        #[command(subcommand)]
        cmd: RepairCmd,
    },
    /// Pause intake: GitHub, shadow and inbox pollers stop picking up work (same as Telegram /pause).
    Pause,
    /// Resume intake (same as Telegram /resume).
    Resume,
    /// Open the dashboard in a browser (prints the URL when headless/SSH).
    /// On a host with a hub service (a `hub.toml` beside the config) that is
    /// the hub dashboard; on a worker-only host the worker's own small page.
    /// Says which one it is.
    Ui {
        /// Only print the URL (which page it is goes to stderr).
        #[arg(long)]
        print: bool,
    },
    /// Install the atr agent skill for installed CLIs only.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Download a GitHub release, verify sha256, swap the binary, refresh
    /// the atr skill, restart the worker and then the hub. Without a version,
    /// does nothing if already on the latest release. Refuses, before it
    /// downloads anything, while the worker has running, queued or
    /// open-session work.
    Upgrade {
        version: Option<String>,
        /// Reinstall even if already on the latest release.
        #[arg(long)]
        force: bool,
        /// Swap the binary now and restart nothing (no idle check). The
        /// services keep running the old version until `atr service restart`.
        #[arg(long)]
        no_restart: bool,
        /// The worker's own follow-the-hub upgrade (#418): started by the
        /// service with `[upgrade] follow_hub`, not by hand.
        #[arg(long, hide = true, requires = "version", conflicts_with_all = ["force", "no_restart"])]
        follow_hub: bool,
    },
    /// Restore the previous binary, config, and database; refresh the atr
    /// skill; restart the worker and then the hub. Refuses while the worker
    /// has work in flight.
    Rollback {
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Show what would be restored and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Full reset: stop and remove the service, delete atr's config, data, logs, and skills.
    Reset {
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Show what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Install, uninstall, or restart the user service.
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Print the configured log file.
    Logs {
        /// Follow new lines (`tail -f`).
        #[arg(short, long)]
        follow: bool,
        /// Only lines that contain this task key.
        #[arg(long)]
        task: Option<String>,
    },
    /// GitHub helpers (per-owner tokens).
    Github {
        #[command(subcommand)]
        cmd: GithubCmd,
    },
    /// Store the bot token, discover chat id, or send a test message.
    Telegram {
        #[command(subcommand)]
        cmd: TelegramCmd,
    },
    /// Check the Slack tokens and post one test message to the alerts channel.
    Slack {
        #[command(subcommand)]
        cmd: SlackCmd,
    },
    /// Shadow-mode commands (side-by-side with an existing runner, no GitHub writes).
    Shadow {
        #[command(subcommand)]
        cmd: ShadowCmd,
    },
    /// Per-repo lessons injected into first-run prompts (`[lessons]`, off by default).
    Lessons {
        #[command(subcommand)]
        cmd: LessonsCmd,
    },
    /// Compare tasks (`atr add --compare a,b`): arms, outcomes, decision.
    Compare {
        #[command(subcommand)]
        cmd: CompareCmd,
    },
    /// Suggest-only issue triage: suggestions are stored locally and nothing
    /// is posted to GitHub until `atr triage approve`.
    Triage {
        #[command(subcommand)]
        cmd: TriageCmd,
    },
}

#[derive(Subcommand, Debug)]
enum TriageCmd {
    /// Queue a triage task for one issue (the model only suggests).
    Run {
        /// Configured repo (name or owner/name).
        #[arg(long)]
        repo: String,
        #[arg(long)]
        issue: i64,
        /// Allowed labels (comma-separated; default bug,duplicate,needs-info,already-fixed).
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        provider: Option<String>,
    },
    /// List suggestions (pending only unless --all).
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show one suggestion in full.
    Show { id: String },
    /// Approve a suggestion: atr adds the label and posts the sanitized comment.
    Approve {
        id: String,
        /// Use this label instead of the suggested one.
        #[arg(long)]
        label: Option<String>,
        /// Use this comment text instead of the suggested one.
        #[arg(long)]
        comment: Option<String>,
        /// Add the label only; post no comment.
        #[arg(long)]
        no_comment: bool,
    },
    /// Reject a suggestion (nothing is posted).
    Reject { id: String },
}

#[derive(Args, Debug)]
struct CliSessionArgs {
    /// Preferred provider for this session.
    #[arg(long)]
    provider: Option<String>,
    /// Session name (task key `cli-<name>`, default `default`).
    #[arg(long)]
    session: Option<String>,
    /// Local directory workspace (edit in place).
    #[arg(long, conflicts_with = "repo")]
    dir: Option<PathBuf>,
    /// Git repository workspace (worktree / branch).
    #[arg(long)]
    repo: Option<String>,
    /// Drop the previous `cli-<name>` task and start a fresh session.
    #[arg(long)]
    new: bool,
}

impl CliSessionArgs {
    fn is_set(&self) -> bool {
        self.provider.is_some()
            || self.session.is_some()
            || self.dir.is_some()
            || self.repo.is_some()
            || self.new
    }

    fn into_tui_opts(self, prompt: Option<String>, require_prompt: bool) -> atr::tui::TuiOpts {
        atr::tui::TuiOpts {
            prompt,
            provider: self.provider,
            session: self.session,
            dir: self.dir,
            repo: self.repo,
            new: self.new,
            require_prompt,
        }
    }
}

/// Bare `atr` is `atr tui` with the top-level session flags (`--repo`, `--dir`,
/// `--provider`, `--session`, `--new`). A present subcommand keeps its own args.
fn command_or_tui(cmd: Option<Cmd>, sess: CliSessionArgs) -> Cmd {
    cmd.unwrap_or(Cmd::Tui { prompt: None, sess })
}

/// Commands `--allow-newer-db` is for (#283): they only read the state db,
/// so they may look at one a newer atr wrote. It is opened read-only, which
/// is what keeps this true whatever such a command calls.
fn only_reads_state(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Doctor { probe: false, .. }
            | Cmd::Status { .. }
            | Cmd::Tasks { cmd: None, .. }
            | Cmd::Usage { .. }
            | Cmd::Logs { .. }
            | Cmd::Slots { cmd: None, .. }
            | Cmd::Hub {
                cmd: HubCmd::Cycles { .. }
            }
            | Cmd::Worker {
                cmd: None | Some(WorkerCmd::List { .. })
            }
    )
}

#[derive(Subcommand, Debug)]
enum CompareCmd {
    /// Show a compare task's arms, outcomes, diff sizes, decision and PR URL.
    Show {
        key: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum LessonsCmd {
    /// List stored lessons (all repos, or one).
    List {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Add a manual lesson (scrubbed for secrets; signal `manual`).
    Add {
        #[arg(long)]
        repo: String,
        text: String,
    },
    /// Delete one lesson (`--id`) or every lesson of a repo.
    Clear {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        id: Option<i64>,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Show how many lessons would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Pin a lesson so pruning never drops it.
    Pin { id: i64 },
    /// Unpin a lesson.
    Unpin { id: i64 },
    /// Print a repo's lessons as markdown (to promote into AGENTS.md by hand).
    Export {
        #[arg(long)]
        repo: String,
    },
}

#[derive(Subcommand, Debug)]
enum SkillsCmd {
    /// Write skills/atr/SKILL.md for each installed CLI (claude, cursor-agent,
    /// codex, grok, gemini, opencode). Missing CLIs are skipped. Configs are untouched.
    Install,
}

#[derive(Subcommand, Debug)]
enum ReposCmd {
    /// List watch targets (shorthand or [[repo]]).
    List,
    /// Add owner/name. Clones into --path when the directory is missing.
    Add {
        github: String,
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Rm {
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum WorkerCmd {
    /// List workers with a live /status check (hub mode; see docs/HUB.md).
    List {
        #[arg(long)]
        json: bool,
        /// Do not contact the workers.
        #[arg(long)]
        no_check: bool,
    },
    /// Check a worker's /status, then write its [[worker]] entry.
    Add {
        #[arg(long)]
        name: String,
        /// Defaults to atr:<name>. The hub adds :ios / :android itself.
        #[arg(long)]
        label: Option<String>,
        /// Tailnet /status URL of the worker (no token).
        #[arg(long)]
        status_url: Option<String>,
        /// The worker is this atr (the hub's own process).
        #[arg(long, conflicts_with = "status_url")]
        local: bool,
        #[arg(long)]
        daytime_only: bool,
        /// HH:MM-HH:MM in the display timezone (default 08:00-20:00).
        #[arg(long)]
        window: Option<String>,
        /// ios,android. Default: what the worker reports.
        #[arg(long, value_delimiter = ',')]
        capabilities: Vec<String>,
        /// Honour the worker's runner lock (busy while held).
        #[arg(long)]
        runner_lock: bool,
        /// Write the entry with enabled = false even if the check fails.
        #[arg(long)]
        disabled: bool,
    },
    /// Remove a [[worker]] entry (the worker's host is untouched).
    Remove {
        #[arg(long)]
        name: String,
    },
    /// Stop giving a worker new lanes; in-flight lanes finish (use before an upgrade).
    Drain {
        #[arg(long)]
        name: String,
    },
    /// Let a drained worker take lanes again.
    Undrain {
        #[arg(long)]
        name: String,
    },
}

#[derive(Subcommand, Debug)]
enum HubCmd {
    /// List open hub cycles (or all recorded cycles with --all).
    Cycles {
        /// Include closed cycles (passed, failed, expired).
        #[arg(long)]
        all: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Close a hub cycle (`<owner/repo>#<n>` or `<repo>#<n>`).
    Reset {
        /// Issue/PR target (`owner/repo#350`, `repo#350`, or `<repo>` with `<n>`).
        target: String,
        /// Optional issue number when passed separately (`owner/repo 350`).
        issue: Option<i64>,
        /// Optional reason recorded in hub events.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum ConfigCmd {
    /// Write a [[repo]] block from repo_path + [github].repo. Leaves those keys in place.
    Migrate,
    /// Print one config key (dotted, e.g. `telegram.assistant.enabled`). Secret keys are refused.
    Get { key: String },
    /// Set one config key (same validation as Telegram /config set), keep comments, back up, SIGHUP the service.
    Set {
        key: String,
        /// Value; several words are joined with spaces.
        #[arg(required = true, num_args = 1.., allow_hyphen_values = true)]
        value: Vec<String>,
    },
    /// Show the shared config: the class lists and repo list the hub publishes (hub), or the copy this worker applied.
    Shared {
        #[arg(long)]
        json: bool,
        /// Hub: do not contact the workers.
        #[arg(long)]
        no_check: bool,
    },
    /// Worker: pull the hub's shared config now and reload the service.
    Pull,
    /// Set or remove one class list ([labels.<name>] providers). On a hub that serves the shared config, workers pull the change.
    Class {
        #[command(subcommand)]
        cmd: ClassCmd,
    },
}

#[derive(Subcommand, Debug)]
enum ClassCmd {
    /// Set the ordered provider list of a class label (`atr config class set atr:code claude grok --strict`).
    Set {
        label: String,
        /// Provider names in order (separate words, or `claude,grok`).
        #[arg(required = true, num_args = 1..)]
        providers: Vec<String>,
        /// Never leave the list.
        #[arg(long, conflicts_with = "loose")]
        strict: bool,
        /// May fall back to the global provider order.
        #[arg(long)]
        loose: bool,
    },
    /// Remove a class list (other keys of that [labels.<name>] stay).
    Remove { label: String },
}

#[derive(Subcommand, Debug)]
enum SlotsCmd {
    /// Free the slot a finished task holds. Its uncommitted and unpushed
    /// work is saved under `refs/atr/leftover/<slot>-<unix-ts>` first; the
    /// task keeps its status.
    Release {
        /// Task keys (or slot paths) from `atr slots`.
        #[arg(required = true)]
        targets: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SelfhealCmd {
    /// Recent actions and the health file (`health.json` / `health.txt`).
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum TasksCmd {
    /// Delete finished, failed, cancelled, or needs_attention tasks (and their history).
    Rm {
        /// Task keys to remove.
        #[arg(required = true, num_args = 1..)]
        keys: Vec<String>,
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
enum RepairCmd {
    /// Give a task the output it should have (default: what its labels give,
    /// else pr). A task resting in waiting, needs_attention, failed or held
    /// also gets a turn that delivers the work left in its worktree (#301).
    Output {
        key: String,
        /// pr, branch, reply, issue-comment, patch, text, webhook, triage
        #[arg(long)]
        output: Option<CliOutput>,
    },
}

#[derive(Subcommand, Debug)]
enum DriverCmd {
    /// Use this [[provider]] as driver; `--model` also sets its model.
    Set {
        provider: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Clear `driver` (default: grok if enabled, else first enabled).
    Clear,
}

#[derive(Subcommand, Debug)]
enum ProvidersCmd {
    /// Add a provider. `--kind` optional when `name` matches a built-in or `[[preset]]`.
    Add {
        name: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        cli: Option<String>,
        #[arg(long = "override")]
        overrides: Vec<String>,
        /// API key for OpenCode presets (stored in shadow.env, never config).
        #[arg(long)]
        key: Option<String>,
        /// Base URL for ollama/spark (or to override a built-in).
        #[arg(long)]
        url: Option<String>,
        /// Non-interactive: use defaults / require `--key` or an existing env/shadow key.
        #[arg(long)]
        yes: bool,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Move a provider to 1-based position N.
    Move {
        name: String,
        #[arg(long)]
        to: usize,
    },
    /// Set [[provider]] model.
    Model {
        name: String,
        model: String,
    },
    /// Find installed CLIs, versions, and signed-in status (same as `atr init`).
    Detect,
}

#[derive(Subcommand, Debug)]
enum ServiceCmd {
    /// Write and load the user services: a hub (`dev.atr.hub` / `atr-hub.service`,
    /// ATR_ROLE=hub) and a worker (`dev.atr.serve` / `atr.service`, ATR_ROLE=worker).
    /// A host that is still one process is moved to the pair, with a backup
    /// (`atr service unsplit` undoes it). Refuses while the worker has work in flight.
    Install {
        /// What to install. Default `split` (hub and worker); a host whose
        /// `[hub_report]` points at a hub on another machine gets `worker`.
        /// `both` is the single process of older versions.
        #[arg(long, value_enum)]
        role: Option<atr::service::InstallRole>,
        /// Print what would be written and loaded; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Reload the worker even when it has running or queued work (interrupts it).
        #[arg(long)]
        force: bool,
        /// Boot out the LaunchAgent of an older product name before installing.
        /// Never pass `dev.atr.serve` or `dev.atr.hub`: this deletes that plist.
        #[arg(long)]
        legacy_label: Option<String>,
    },
    /// Write the installed service files again as this atr writes them (new
    /// plist or unit keys), keeping each service's role and config, and
    /// reload the ones that changed: the worker first, the hub last. Saves
    /// the state dbs first. Refuses while the worker has work in flight.
    /// (Not `atr upgrade`, which replaces the binary.)
    Upgrade {
        /// Print what would be written and reloaded; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Reload the worker even when it has running or queued work (interrupts it).
        #[arg(long)]
        force: bool,
    },
    /// Stop and remove the worker and the hub service, and the `.bak` copy
    /// of each service file.
    Uninstall {
        /// Remove only this one.
        #[arg(long, value_enum)]
        only: Option<atr::service::Kind>,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Show what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Restart the worker first, then the hub. Refuses while the worker has
    /// running, queued or open-session work.
    Restart {
        /// Restart only this one (`hub` never interrupts a task).
        #[arg(long, value_enum)]
        only: Option<atr::service::Kind>,
        /// Restart the worker even when it has work in flight (interrupts it).
        #[arg(long)]
        force: bool,
    },
    /// Undo the last move to a hub and a worker: restore the saved config and
    /// service file, remove the hub service, start the single process again.
    /// (Not `atr rollback`, which restores the previous binary.)
    Unsplit {
        /// Roll back even when the worker has work in flight (interrupts it).
        #[arg(long)]
        force: bool,
    },
    /// Move the Telegram and Slack bot to the hub service or back to the
    /// worker service: off in one config, then on in the other, never on in
    /// both. Saves both files under `move-bot-backup/<time>/` first;
    /// restarts nothing. A move that was stopped halfway is finished by the
    /// next run. `atr service move-bot worker` undoes `move-bot hub`. Exits
    /// 1 when a service did not hand over in time (the files moved).
    MoveBot {
        /// The service that runs the bot from now on.
        #[arg(value_enum)]
        to: atr::service::Kind,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum GithubCmd {
    /// Per-owner GitHub tokens (values live only in shadow.env).
    Token {
        #[command(subcommand)]
        cmd: GithubTokenCmd,
    },
}

#[derive(Subcommand, Debug)]
enum GithubTokenCmd {
    /// Store a token for <owner> (hidden prompt, or stdin when piped), map it in [github.tokens], validate.
    Set {
        owner: String,
        /// Env var name (default ATR_GH_TOKEN_<OWNER>).
        #[arg(long)]
        env_var: Option<String>,
    },
    /// Owners, env var names, status and days left (never values).
    List,
    /// Remove <owner>'s mapping and its value from shadow.env.
    Remove {
        owner: String,
        /// Skip the confirmation prompt.
        #[arg(short, long)]
        yes: bool,
        /// Show what would be removed and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum SlackCmd {
    /// Bot token (auth.test), one test message to [slack.alerts] channel, and
    /// the app-level token for Socket Mode when allowed_user_ids is set.
    Test,
}

#[derive(Subcommand, Debug)]
enum TelegramCmd {
    /// Token → shadow.env, discover chat via /start, write allowed_chat_ids.
    Setup,
    /// Send a test message to allowed_chat_ids.
    Test,
}

#[derive(Subcommand, Debug)]
enum ShadowCmd {
    /// Per-task table plus totals. `--since` is a duration (`7d`) or RFC3339.
    Report {
        #[arg(long)]
        since: Option<String>,
        /// Print JSON instead of the table.
        #[arg(long)]
        json: bool,
        /// Write JSON to this path (implies `--json`).
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

fn parse_cli_duration(s: &str) -> Result<std::time::Duration, String> {
    atr::duration::parse_duration(s).map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let verbose = cli.verbose;
    match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{}", format_cli_error(&e, verbose));
            ExitCode::from(1)
        }
    }
}

/// One line by default. `--verbose` keeps the anyhow chain (`{e:#}`).
fn format_cli_error(err: &anyhow::Error, verbose: bool) -> String {
    if verbose {
        format!("{err:#}")
    } else {
        format!("{err}")
    }
}

fn reject_session_flags(cmd: &Option<Cmd>, sess: &CliSessionArgs) -> Result<()> {
    if cmd.is_some() && sess.is_set() {
        bail!(
            "--provider, --session, --dir, --repo and --new belong to a bare `atr`, `atr tui`, or `atr ask`"
        );
    }
    Ok(())
}

fn usage_json_applies(plan: bool, json: bool) -> Result<()> {
    if json && !plan {
        bail!("--json is only for `atr usage --plan`");
    }
    Ok(())
}

fn slots_json_applies(json: bool, releasing: bool) -> Result<()> {
    if json && releasing {
        bail!("--json applies to `atr slots`, not to `atr slots release`");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum UsageBy {
    Day,
    Provider,
}

impl UsageBy {
    fn group(self) -> atr::usage::GroupBy {
        match self {
            Self::Day => atr::usage::GroupBy::Day,
            Self::Provider => atr::usage::GroupBy::Provider,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliOutput {
    Reply,
    Pr,
    #[value(name = "issue-comment", alias = "issue_comment")]
    IssueComment,
    Branch,
    Patch,
    Text,
    Webhook,
    Triage,
}

impl CliOutput {
    fn as_str(self) -> &'static str {
        match self {
            Self::Reply => "reply",
            Self::Pr => "pr",
            Self::IssueComment => "issue-comment",
            Self::Branch => "branch",
            Self::Patch => "patch",
            Self::Text => "text",
            Self::Webhook => "webhook",
            Self::Triage => "triage",
        }
    }
}

/// User-facing commands (TUI, ask, add, …): offer `atr init` on a TTY
/// when config is missing. `atr serve` / service stay strict.
async fn open_after_init(path: PathBuf, starting: &str) -> Result<std::sync::Arc<Shared>> {
    let outcome = atr::init::ensure_config(&path).await?;
    if outcome.ran_init {
        if let Some(c) = &outcome.doctor_callout {
            eprint!("{c}");
        }
        eprintln!("Starting {starting}…");
    }
    Shared::open(path)
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let path = cli.config.unwrap_or_else(default_config_path);
    reject_session_flags(&cli.cmd, &cli.sess)?;
    let cmd = command_or_tui(cli.cmd, cli.sess);
    if !matches!(cmd, Cmd::Serve { .. } | Cmd::Tui { .. } | Cmd::Ask { .. }) {
        atr::logrotate::init_tracing(None);
    }
    if cli.allow_newer_db {
        if !only_reads_state(&cmd) {
            anyhow::bail!(
                "{} is only for `atr doctor` and the commands that only read (status, tasks, usage, logs, slots, `hub cycles`, `worker list`): this atr cannot write a state db of a newer schema. Upgrade atr or restore the backup of the db.",
                atr::db::schema::ALLOW_NEWER_FLAG
            );
        }
        atr::db::schema::allow_newer_read_only();
    }
    match cmd {
        Cmd::Init {
            yes,
            force,
            no_service,
            force_service,
        } => {
            let text = atr::init::run_and_doctor(atr::init::InitOpts {
                yes,
                force,
                no_service,
                force_service,
                config_path: path,
            })
            .await?;
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Serve {
            role,
            import_history,
        } => {
            // Before anything that can fail: a service that cannot start is
            // started again and again, and every try adds to its stderr file.
            atr::bootlog::trim_at_start();
            let shared = Shared::open(path)?;
            {
                let log = atr::util::read_or_recover(&shared.config).log.clone();
                atr::logrotate::init_tracing(Some(&log));
            }
            atr::bootlog::spawn_watch();
            if import_history {
                let cfg = atr::util::read_or_recover(&shared.config).clone();
                if cfg.hub.enabled && role != app::Role::Worker {
                    let dropped = atr::hub::import_history(&shared.db, &cfg)?;
                    tracing::warn!(
                        dropped,
                        "hub: --import-history: tasks the workers show now are adopted, and may be woken for"
                    );
                } else {
                    tracing::warn!("--import-history ignored: this process does not run a hub");
                }
            }
            app::serve(shared, role).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Mcp => {
            let shared = Shared::open(path)?;
            atr::mcp::serve_stdio(shared).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Submit {
            key,
            message,
            body,
            body_file,
            source,
            repo,
            issue,
            shadow,
            tests_ok,
            interrupt,
            check_only,
            labels,
            run_timeout,
            stall_resumes,
            overflow_on_cap,
            liveness_paths,
        } => {
            let liveness_paths = (!liveness_paths.is_empty()).then_some(liveness_paths);
            let text = match message.as_deref() {
                Some("-") => read_stdin_body()?,
                Some(m) => m.to_string(),
                None => read_body(body, body_file)?,
            };
            let cfg = load_config(&path)?;
            let auth = atr::mcp::auth_header(&cfg.mcp);
            if let Ok(status) = http_submit(HttpSubmitReq {
                listen: &cfg.listen,
                auth: auth.as_deref(),
                key: &key,
                body: &text,
                source: &source,
                repo: repo.as_deref(),
                issue,
                shadow,
                tests_ok,
                interrupt,
                check_only,
                labels: &labels,
                run_timeout: run_timeout.as_deref(),
                stall_resumes,
                overflow_on_cap,
                liveness_paths: liveness_paths.as_deref(),
            }) {
                return Ok(match status {
                    200 => ExitCode::SUCCESS,
                    202 => ExitCode::from(EX_TEMPFAIL as u8),
                    _ => ExitCode::from(1),
                });
            }
            let shared = Shared::open(path)?;
            match shared.submit_with(
                &key,
                &text,
                &source,
                repo.as_deref(),
                issue,
                shadow,
                tests_ok,
                atr::SubmitOpts {
                    check_only,
                    labels: labels.join(","),
                    run_timeout: run_timeout.clone().unwrap_or_default(),
                    stall_resumes,
                    overflow_on_cap,
                    liveness_paths,
                    ..atr::SubmitOpts::default()
                },
            )? {
                SubmitOutcome::Accepted => Ok(ExitCode::SUCCESS),
                SubmitOutcome::Queued => {
                    if interrupt {
                        let i = shared.interrupt_live(&key)?;
                        eprintln!("interrupt: {}", i.as_str());
                    }
                    Ok(ExitCode::from(EX_TEMPFAIL as u8))
                }
            }
        }
        Cmd::Message {
            to,
            all,
            from,
            body,
            body_file,
        } => {
            let text = read_body(body, body_file)?;
            let shared = Shared::open(path)?;
            let receipt = atr::swarm::send_task_message(
                &shared,
                atr::swarm::TaskMessageRequest {
                    from_key: from.unwrap_or_default(),
                    to_key: to,
                    broadcast: all,
                    message: text,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Add {
            prompt,
            body,
            body_file,
            dir,
            repo,
            output,
            webhook,
            patch,
            key,
            provider,
            model,
            title,
            needs,
            after,
            compare,
            check_only,
            labels,
            run_timeout,
            stall_resumes,
            overflow_on_cap,
            loop_flows,
            pr,
            liveness_paths,
            branch,
            base,
        } => {
            let liveness_paths = (!liveness_paths.is_empty()).then_some(liveness_paths);
            let needs = atr::task::parse_needs(&needs)?;
            let text = if let Some(p) = prompt.filter(|s| !s.trim().is_empty()) {
                if body.is_some() || body_file.is_some() {
                    anyhow::bail!("pass the prompt as an argument or --body, not both");
                }
                p
            } else {
                read_body(body, body_file)?
            };
            let shared = open_after_init(path, "atr add").await?;
            let cfg = atr::util::read_or_recover(&shared.config).clone();
            atr::task::check_prompt_bytes(&text, cfg.max_prompt_bytes)?;
            // Before http_create: any error from it falls back to a local submit.
            cfg.ensure_one_class_label(&labels.join(","))?;
            atr::task::validate_overrides(&cfg, provider.as_deref(), model.as_deref(), &needs)?;
            if let Some(d) = run_timeout.as_deref() {
                atr::duration::parse_duration(d)?;
            }
            let title = title
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| atr::task::title_from_prompt(&text));
            let mut gh_repo: Option<String> = None;
            // A key that names a stored task makes this a follow-up (#337):
            // without --output / --dir / --repo it keeps the task's own.
            let existing = match key.as_deref() {
                Some(k) => shared.db.get_task(k)?,
                None => None,
            };
            let output = output.map(|o| o.as_str().to_string());
            // --compare judges arms on a git diff: it still needs --repo.
            let keeps_workspace =
                existing.is_some() && dir.is_none() && repo.is_none() && compare.is_none();
            let keeps_output = existing.is_some() && output.is_none();
            let (workspace_kind, repo_path, allow_empty) =
                if let Some(t) = existing.as_ref().filter(|_| keeps_workspace) {
                    (
                        atr::task::WorkspaceKind::parse(&t.workspace_kind)
                            .unwrap_or(atr::task::WorkspaceKind::None),
                        None,
                        false,
                    )
                } else if let Some(d) = dir {
                    let p = atr::task::resolve_dir(&d.display().to_string())?;
                    (
                        atr::task::WorkspaceKind::Dir,
                        Some(p.display().to_string()),
                        false,
                    )
                } else if let Some(r) = repo.as_deref() {
                    if let Some(entry) = cfg.resolve_repo_filter(r) {
                        gh_repo = Some(entry.github.clone()).filter(|g| !g.is_empty());
                        (
                            atr::task::WorkspaceKind::Git,
                            Some(entry.path.display().to_string()),
                            false,
                        )
                    } else {
                        let p = atr::task::resolve_git_repo(r)?;
                        (
                            atr::task::WorkspaceKind::Git,
                            Some(p.display().to_string()),
                            false,
                        )
                    }
                } else {
                    (atr::task::WorkspaceKind::None, None, true)
                };
            let output_kind = match (output.as_deref(), existing.as_ref()) {
                (Some(o), _) => atr::task::OutputKind::parse(o)?,
                (None, Some(t)) => atr::task::OutputKind::parse(&t.output_kind)
                    .unwrap_or(atr::task::OutputKind::Reply),
                (None, None) if branch.is_some() => atr::task::OutputKind::Branch,
                (None, None) => atr::task::OutputKind::Reply,
            };
            // Checked on the pair the task ends up with, a kept output too:
            // a `pr` task moved to --dir must not push from that folder.
            if output_kind.needs_git() && workspace_kind != atr::task::WorkspaceKind::Git {
                if keeps_output {
                    anyhow::bail!(
                        "this task's output {} needs --repo; pass --output to change it",
                        output_kind.as_str()
                    );
                }
                anyhow::bail!("output {} needs --repo", output_kind.as_str());
            }
            let target_branch = match branch.as_deref() {
                Some(b) => {
                    if !matches!(
                        output_kind,
                        atr::task::OutputKind::Branch | atr::task::OutputKind::PullRequest
                    ) {
                        anyhow::bail!(
                            "--branch needs --output branch or --output pr, not {}",
                            output_kind.as_str()
                        );
                    }
                    let repo_dir = PathBuf::from(repo_path.as_deref().unwrap_or_default());
                    let (target, open) = atr::target_branch::check_for_add(
                        &cfg,
                        &shared.config_path,
                        &repo_dir,
                        gh_repo.as_deref(),
                        b,
                        base.as_deref(),
                        output_kind == atr::task::OutputKind::PullRequest,
                    )?;
                    match open {
                        Some(pr) => eprintln!("branch {}: updates {}", target.branch, pr.url),
                        None if output_kind == atr::task::OutputKind::PullRequest => eprintln!(
                            "branch {}: no open pull request; opens one against {}",
                            target.branch, target.base
                        ),
                        None => eprintln!("branch {}: pushes to origin", target.branch),
                    }
                    Some(target)
                }
                None => None,
            };
            let output_spec = webhook.or_else(|| patch.map(|p| p.display().to_string()));
            let mut claim_guard = None;
            let key = match key {
                Some(k) => k,
                None => {
                    let k = atr::task::allocate_key(&shared.db, &cfg.task_key_prefix, &title)?;
                    claim_guard = Some(atr::db::KeyClaimGuard::new(&shared.db, k.clone()));
                    k
                }
            };
            let body = format!("# {title}\n\n{text}");
            if let Some(arms) = compare.as_deref() {
                if workspace_kind != atr::task::WorkspaceKind::Git {
                    anyhow::bail!("--compare needs --repo (arms are judged on their git diff)");
                }
                let providers = atr::compare::parse_arms(&cfg, arms)?;
                let keys = atr::compare::add(
                    &shared,
                    &cfg,
                    &atr::compare::CompareSpec {
                        key: key.clone(),
                        repo: repo_path.clone().unwrap_or_default(),
                        issue: None,
                        message: body,
                        output_kind: output_kind.as_str().into(),
                        output_spec: output_spec.unwrap_or_default(),
                        title: title.clone(),
                        labels: String::new(),
                        providers,
                    },
                )?;
                if let Some(g) = claim_guard.as_mut() {
                    g.keep();
                }
                println!("{key}");
                eprintln!("arms: {}", keys.join(", "));
                return Ok(ExitCode::SUCCESS);
            }
            let auth = atr::mcp::auth_header(&cfg.mcp);
            if let Ok(status) = http_create(HttpCreateReq {
                listen: &cfg.listen,
                auth: auth.as_deref(),
                key: &key,
                body: &text,
                repo: repo_path.as_deref(),
                workspace: (!keeps_workspace).then_some(workspace_kind.as_str()),
                output: (!keeps_output).then_some(output_kind.as_str()),
                output_spec: output_spec.as_deref(),
                title: title.as_str(),
                provider: provider.as_deref(),
                model: model.as_deref(),
                as_dir: matches!(workspace_kind, atr::task::WorkspaceKind::Dir),
                needs: &needs,
                after: &after,
                check_only,
                labels: &labels,
                run_timeout: run_timeout.as_deref(),
                stall_resumes,
                overflow_on_cap,
                loop_flows: loop_flows.as_deref(),
                pr,
                liveness_paths: liveness_paths.as_deref(),
                target_branch: target_branch.as_ref(),
            }) {
                if matches!(status, 200 | 202) {
                    if let Some(g) = claim_guard.as_mut() {
                        g.keep();
                    }
                }
                println!("{key}");
                return Ok(match status {
                    200 => ExitCode::SUCCESS,
                    202 => ExitCode::from(EX_TEMPFAIL as u8),
                    _ => ExitCode::from(1),
                });
            }
            drop(cfg);
            let outcome = shared.submit_with_model(
                &key,
                &body,
                "cli",
                repo_path.as_deref(),
                None,
                false,
                false,
                atr::SubmitOpts {
                    workspace_kind: (!keeps_workspace).then(|| workspace_kind.as_str().into()),
                    output_kind: (!keeps_output).then(|| output_kind.as_str().into()),
                    output_spec,
                    source_kind: Some("cli".into()),
                    title: Some(title),
                    allow_empty_repo: allow_empty,
                    provider_hint: provider.clone(),
                    needs: needs.clone(),
                    after: after.clone(),
                    agent: None,
                    check_only,
                    labels: labels.join(","),
                    run_timeout: run_timeout.clone().unwrap_or_default(),
                    stall_resumes,
                    overflow_on_cap,
                    loop_flows,
                    pr,
                    changed_files: None,
                    liveness_paths,
                    target_branch,
                    soft_model: None,
                    clear_provider_hint: false,
                },
                model.as_deref(),
            )?;
            if let Some(g) = claim_guard.as_mut() {
                g.keep();
            }
            println!("{key}");
            match outcome {
                SubmitOutcome::Accepted => Ok(ExitCode::SUCCESS),
                SubmitOutcome::Queued => Ok(ExitCode::from(EX_TEMPFAIL as u8)),
            }
        }
        Cmd::Triage { cmd } => run_triage_cmd(path, cmd).await,
        Cmd::Ask { prompt, sess } => {
            let shared = open_after_init(path, "atr ask").await?;
            {
                let log = atr::util::read_or_recover(&shared.config).log.clone();
                atr::logrotate::init_session_tracing(&log);
            }
            atr::tui::run_oneshot(shared, sess.into_tui_opts(Some(prompt), true)).await
        }
        Cmd::Tui { prompt, sess } => {
            let shared = open_after_init(path, "atr tui").await?;
            {
                let log = atr::util::read_or_recover(&shared.config).log.clone();
                atr::logrotate::init_session_tracing(&log);
            }
            atr::tui::run(shared, sess.into_tui_opts(prompt, false)).await
        }
        Cmd::Status {
            json,
            repo,
            failed,
            running,
            waiting,
            done,
            since,
            limit,
            watch,
            all,
            check,
        } => {
            let shared = open_after_init(path, "atr status").await?;
            Ok(app::run_status(
                &shared,
                &atr::StatusCli {
                    json,
                    repo,
                    failed,
                    running,
                    waiting,
                    done,
                    since,
                    limit,
                    watch,
                    all,
                    check,
                },
            ))
        }
        Cmd::Repos { cmd } => {
            match cmd.unwrap_or(ReposCmd::List) {
                ReposCmd::List => {
                    let cfg = load_config(&path)?;
                    print!("{}", atr::repos::list_text(&cfg));
                }
                ReposCmd::Add {
                    github,
                    path: repo_path,
                    label,
                    name,
                } => {
                    let msg = atr::repos::add(
                        &path,
                        &github,
                        atr::repos::AddOpts {
                            path: &repo_path,
                            label: label.as_deref(),
                            name: name.as_deref(),
                            clone_if_missing: true,
                        },
                    )?;
                    print!("{msg}");
                }
                ReposCmd::Enable { name } => {
                    print!("{}", atr::repos::set_enabled(&path, &name, true)?)
                }
                ReposCmd::Disable { name } => {
                    print!("{}", atr::repos::set_enabled(&path, &name, false)?)
                }
                ReposCmd::Rm { name } => print!("{}", atr::repos::remove(&path, &name)?),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Worker { cmd } => {
            match cmd.unwrap_or(WorkerCmd::List {
                json: false,
                no_check: false,
            }) {
                WorkerCmd::List { json, no_check } => {
                    let cfg = load_config(&path)?;
                    let local = if !no_check && cfg.workers.iter().any(|w| w.local && w.enabled) {
                        Shared::open(path.clone()).ok().map(|s| s.status_json())
                    } else {
                        None
                    };
                    // Heartbeats workers pushed to this hub, from its state db.
                    let hub_db = cfg
                        .hub
                        .enabled
                        .then(|| atr::db::Db::open(&cfg.state_db).ok())
                        .flatten();
                    let rows = atr::worker_cmd::list_with_heartbeats(
                        &cfg,
                        hub_db.as_ref(),
                        &|w| {
                            if w.local {
                                return local
                                    .clone()
                                    .ok_or_else(|| anyhow::anyhow!("cannot open local state"));
                            }
                            atr::hub::http_status(&w.status_url, std::time::Duration::from_secs(8))
                        },
                        !no_check,
                    );
                    if json {
                        println!("{}", serde_json::to_string_pretty(&rows)?);
                    } else {
                        print!("{}", atr::worker_cmd::list_text(&cfg, &rows));
                    }
                }
                WorkerCmd::Add {
                    name,
                    label,
                    status_url,
                    local,
                    daytime_only,
                    window,
                    capabilities,
                    runner_lock,
                    disabled,
                } => {
                    let msg = atr::worker_cmd::add(
                        &path,
                        atr::worker_cmd::AddOpts {
                            name: &name,
                            label: label.as_deref(),
                            status_url: status_url.as_deref(),
                            local,
                            daytime_only,
                            window: window.as_deref(),
                            capabilities: &capabilities,
                            disabled,
                            runner_lock,
                        },
                        &|u| atr::hub::http_status(u, std::time::Duration::from_secs(10)),
                    )?;
                    print!("{msg}");
                }
                WorkerCmd::Remove { name } => print!("{}", atr::worker_cmd::remove(&path, &name)?),
                WorkerCmd::Drain { name } => {
                    print!("{}", atr::worker_cmd::set_drain(&path, &name, true)?)
                }
                WorkerCmd::Undrain { name } => {
                    print!("{}", atr::worker_cmd::set_drain(&path, &name, false)?);
                    // On the hub: also drop what a `/drain --cancel` left.
                    let cfg = load_config(&path)?;
                    if cfg.hub.enabled {
                        let db = atr::db::Db::open(&cfg.state_db)?;
                        print!("{}", atr::worker_cmd::undrain_cleanup(&cfg, &db, &name));
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Hub { cmd } => {
            let cfg = load_config(&path)?;
            let db = atr::db::Db::open(&cfg.state_db)?;
            match cmd {
                HubCmd::Cycles { all, json } => {
                    let rows =
                        atr::hub_cmd::cycles_with_max_tries(&db, all, cfg.hub.pr_watch_max_tries)?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&rows)?);
                    } else {
                        print!("{}", atr::hub_cmd::cycles_text(&rows, all));
                    }
                }
                HubCmd::Reset {
                    target,
                    issue,
                    reason,
                } => {
                    print!(
                        "{}",
                        atr::hub_cmd::reset(&cfg, &db, &target, issue, reason.as_deref())?
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Config { cmd } => match cmd {
            ConfigCmd::Migrate => {
                print!("{}", atr::repos::migrate_text(&path)?);
                Ok(ExitCode::SUCCESS)
            }
            ConfigCmd::Get { key } => {
                println!("{key} = {}", atr::config_edit::get_value(&path, &key)?);
                Ok(ExitCode::SUCCESS)
            }
            ConfigCmd::Set { key, value } => {
                let c = atr::config_edit::apply_set(&path, &key, &value.join(" "))?;
                println!("set {} {} → {}", c.key, c.old, c.new);
                Ok(ExitCode::SUCCESS)
            }
            ConfigCmd::Shared { json, no_check } => {
                let cfg = load_config(&path)?;
                let db = atr::db::Db::open(&cfg.state_db).ok();
                let drifts = if cfg.shared_config.serve {
                    atr::worker_cmd::shared_drifts(
                        &cfg,
                        &|w| {
                            atr::hub::http_status(&w.status_url, std::time::Duration::from_secs(8))
                        },
                        !no_check,
                    )
                } else {
                    Vec::new()
                };
                if json {
                    let v = atr::shared_config::cli_json(&cfg, db.as_ref(), &drifts);
                    println!("{}", serde_json::to_string_pretty(&v)?);
                } else {
                    print!("{}", atr::shared_config::text(&cfg, db.as_ref(), &drifts));
                }
                Ok(ExitCode::SUCCESS)
            }
            ConfigCmd::Pull => {
                print!("{}", atr::shared_config::pull_cli(&path)?);
                Ok(ExitCode::SUCCESS)
            }
            ConfigCmd::Class { cmd } => {
                let c = match cmd {
                    ClassCmd::Set {
                        label,
                        providers,
                        strict,
                        loose,
                    } => {
                        let words: Vec<&str> = providers.iter().map(String::as_str).collect();
                        let list = atr::shared_config::parse_provider_list(&words);
                        if list.is_empty() {
                            anyhow::bail!("give at least one provider name");
                        }
                        let strict = match (strict, loose) {
                            (true, _) => Some(true),
                            (_, true) => Some(false),
                            _ => None,
                        };
                        atr::shared_config::set_class(&path, &label, &list, strict)?
                    }
                    ClassCmd::Remove { label } => {
                        atr::shared_config::set_class(&path, &label, &[], None)?
                    }
                };
                println!("{} {} → {}", c.key, c.old, c.new);
                let cfg = load_config(&path)?;
                if cfg.shared_config.serve {
                    println!(
                        "shared config is now {}; workers pull it on their next poll",
                        atr::shared_config::Published::from_config(&cfg).version
                    );
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Cmd::Driver { cmd } => {
            match cmd {
                Some(DriverCmd::Set { provider, model }) => {
                    atr::providers_edit::set_driver(&path, Some(&provider), model.as_deref())?
                }
                Some(DriverCmd::Clear) => atr::providers_edit::set_driver(&path, None, None)?,
                None => {}
            }
            print!("{}", atr::providers_edit::driver_text(&load_config(&path)?));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Providers { cmd } => {
            match cmd {
                None => {
                    let cfg = load_config(&path)?;
                    let shared = Shared::open(path).ok();
                    print!(
                        "{}",
                        atr::providers_edit::list_text(&cfg, shared.as_deref())
                    );
                }
                Some(ProvidersCmd::Add {
                    name,
                    kind,
                    model,
                    cli,
                    overrides,
                    key,
                    url,
                    yes,
                }) => atr::providers_edit::add(
                    &path,
                    &name,
                    atr::providers_edit::AddOpts {
                        kind: kind.as_deref(),
                        model: model.as_deref(),
                        cli: cli.as_deref(),
                        overrides: &overrides,
                        key: key.as_deref(),
                        url: url.as_deref(),
                        yes,
                    },
                )?,
                Some(ProvidersCmd::Enable { name }) => {
                    atr::providers_edit::set_enabled(&path, &name, true)?
                }
                Some(ProvidersCmd::Disable { name }) => {
                    atr::providers_edit::set_enabled(&path, &name, false)?
                }
                Some(ProvidersCmd::Move { name, to }) => {
                    atr::providers_edit::move_to(&path, &name, to)?
                }
                Some(ProvidersCmd::Model { name, model }) => {
                    atr::providers_edit::set_model(&path, &name, &model)?
                }
                Some(ProvidersCmd::Detect) => {
                    let d = atr::detect::discover(&atr::detect::current_env());
                    let cfg = load_config(&path).ok();
                    print!("{}", atr::detect::format_report(&d, cfg.as_ref()));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Tasks {
            key,
            verbose,
            cmd,
            repo,
        } => {
            let shared = Shared::open(path)?;
            match cmd {
                Some(TasksCmd::Rm { keys, dry_run, yes }) => {
                    let preview = format!("would remove {}", keys.join(" "));
                    if let Some(code) = confirm_or_stop("atr tasks rm", &preview, yes, dry_run)? {
                        if dry_run {
                            app::remove_tasks(&shared, &keys, true)?;
                        }
                        return Ok(code);
                    }
                    app::remove_tasks(&shared, &keys, false)?;
                }
                None => {
                    app::print_tasks(&shared, key.as_deref(), verbose, repo.as_deref())?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Usage {
            days,
            period,
            from,
            to,
            by,
            repo,
            plan,
            json,
        } => {
            let shared = Shared::open(path)?;
            usage_json_applies(plan, json)?;
            if plan {
                let cfg = atr::util::read_or_recover(&shared.config).clone();
                let rows = atr::plan_usage::refresh(&cfg.providers, &shared.db).await;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&atr::plan_usage::rows_json(&rows))?
                    );
                } else {
                    print!("{}", atr::plan_usage::format_text(&rows));
                }
            } else {
                let period =
                    atr::usage::resolve(period.as_deref(), days, from.as_deref(), to.as_deref())?;
                app::print_usage(&shared, &period, by.group(), repo.as_deref())?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Doctor {
            cache,
            json,
            probe,
            probe_providers,
            probe_timeout,
            live,
        } => {
            if live {
                let cfg = load_config(&path)?;
                let db = atr::db::Db::open(&cfg.state_db)?;
                let report = atr::selfcheck::live_report(&cfg, &db);
                if json {
                    println!("{}", report.to_json());
                } else {
                    print!("{}", report.format());
                }
                return Ok(if report.ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                });
            }
            let probe_opts = if probe {
                Some(atr::probe::ProbeOpts {
                    providers: probe_providers,
                    timeout: atr::duration::parse_duration(&probe_timeout)?,
                })
            } else {
                None
            };
            let outcome = atr::init::ensure_config(&path).await?;
            if outcome.ran_init {
                if let Some(c) = &outcome.doctor_callout {
                    eprint!("{c}");
                }
                eprintln!("Starting atr doctor…");
            }
            let cfg = load_config(&path)?;
            let mut report =
                atr::doctor::run_with_probe(&cfg, &path, cache, probe_opts.as_ref()).await;
            if let Ok(shared) = Shared::open(path.clone()) {
                let cfg = atr::util::read_or_recover(&shared.config).clone();
                atr::selfheal::push_queue_checks(&mut report.checks, &cfg, &shared);
                report.problems = report
                    .checks
                    .iter()
                    .filter(|c| c.status != atr::doctor::Status::Ok)
                    .count();
            }
            if json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.format());
            }
            if report.ok() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(1))
            }
        }
        Cmd::Selfheal { cmd } => {
            let shared = open_after_init(path, "atr selfheal").await?;
            match cmd {
                SelfhealCmd::Status { json } => {
                    if json {
                        println!("{}", atr::selfheal::status_json(&shared));
                    } else {
                        print!("{}", atr::selfheal::status_text(&shared));
                    }
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
        Cmd::Gc {
            dry_run,
            yes,
            force,
            older_than,
            history_older_than,
            tasks,
            repo,
            status,
        } => {
            let older = older_than
                .as_deref()
                .map(atr::duration::parse_duration)
                .transpose()?;
            let history = history_older_than
                .as_deref()
                .map(atr::duration::parse_duration)
                .transpose()?;
            let shared = Shared::open(path)?;
            let filter = tasks.then_some(atr::gc::TaskGc { repo, status });
            if let Some(code) = confirm_or_stop(
                "atr gc",
                "would prune old worktrees, events, runs, and opted-in task rows",
                yes,
                dry_run,
            )? {
                if dry_run {
                    let report =
                        atr::gc::run(&shared, true, force, older, history, filter.as_ref())?;
                    print!("{}", report.text(true));
                }
                return Ok(code);
            }
            let report = atr::gc::run(&shared, false, force, older, history, filter.as_ref())?;
            print!("{}", report.text(false));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Compare { cmd } => {
            let shared = Shared::open(path.clone())?;
            let cfg = atr::util::read_or_recover(&shared.config).clone();
            match cmd {
                CompareCmd::Show { key, json } => {
                    if json {
                        let v = atr::compare::show_json(&cfg, &shared.db, &key)?;
                        println!("{}", serde_json::to_string_pretty(&v)?);
                    } else {
                        print!("{}", atr::compare::show_text(&cfg, &shared.db, &key)?);
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Lessons { cmd } => run_lessons_cmd(path, cmd),
        Cmd::Shadow { cmd } => match cmd {
            ShadowCmd::Report {
                since,
                json,
                output,
            } => {
                let shared = Shared::open(path)?;
                let since_ts = match since.as_deref() {
                    Some(s) => Some(atr::shadow::parse_since(s)?),
                    None => None,
                };
                let as_json = json || output.is_some();
                let cfg = atr::util::read_or_recover(&shared.config).clone();
                let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
                let tz = &cfg.display_timezone;
                let text = if as_json {
                    atr::shadow::report_json_tz_usage(&shared.db, since_ts.as_deref(), tz, &names)?
                } else {
                    atr::shadow::report_text_tz_usage(&shared.db, since_ts.as_deref(), tz, &names)?
                };
                if let Some(p) = output {
                    std::fs::write(&p, &text).with_context(|| format!("write {}", p.display()))?;
                } else {
                    print!("{text}");
                }
                Ok(ExitCode::SUCCESS)
            }
        },
        Cmd::Slots { json, cmd } => {
            slots_json_applies(json, cmd.is_some())?;
            let shared = Shared::open(path)?;
            match cmd {
                None => {
                    let views = atr::poolslots::list(&shared.db)?;
                    if json {
                        println!("{}", atr::poolslots::list_json(&views));
                    } else {
                        let tz = shared
                            .config
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .display_timezone
                            .clone();
                        print!("{}", atr::poolslots::list_text(&views, &tz));
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Some(SlotsCmd::Release { targets }) => {
                    let mut failed = false;
                    for target in &targets {
                        match atr::poolslots::release(&shared, target) {
                            Ok(done) => print!("{}", done.text()),
                            Err(e) => {
                                eprintln!("{target}: {e:#}");
                                failed = true;
                            }
                        }
                    }
                    Ok(if failed {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    })
                }
            }
        }
        Cmd::Cancel { key, force } => {
            if let Ok(cfg) = load_config(&path) {
                match http_cancel(
                    &cfg.listen,
                    atr::mcp::auth_header(&cfg.mcp).as_deref(),
                    &key,
                    force,
                ) {
                    Ok(()) => {
                        println!("{}", atr::app::Shared::cancel_ok_line(&key, force));
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("--force") || msg.contains("unknown task") {
                            return Err(e);
                        }
                    }
                }
            }
            let shared = Shared::open(path)?;
            shared.cancel(&key, force)?;
            println!("{}", atr::app::Shared::cancel_ok_line(&key, force));
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Retry { key } => {
            let cfg = load_config(&path)?;
            match http_post_json(&cfg, &format!("tasks/{key}/retry")) {
                Ok(_) => {}
                Err(PostErr::Unreachable(e)) => {
                    // No running service: queue it in the database; the next `atr serve` picks it up.
                    Shared::open(path)?.retry(&key)?;
                    eprintln!(
                        "atr serve not reachable ({e}); queued in the database for the next start"
                    );
                }
                Err(PostErr::Refused(e)) => return Err(e),
            }
            println!("retried {key}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Repair {
            cmd: RepairCmd::Output { key, output },
        } => {
            let shared = Shared::open(path)?;
            let output = output.map(|o| o.as_str().to_string());
            let done = atr::repair::output(&shared, &key, output.as_deref())?;
            println!("{}", done.note);
            Ok(ExitCode::SUCCESS)
        }
        c @ (Cmd::Pause | Cmd::Resume) => {
            let pause = matches!(c, Cmd::Pause);
            let cfg = load_config(&path)?;
            let route = if pause {
                "intake/pause"
            } else {
                "intake/resume"
            };
            match http_post_json(&cfg, route) {
                Ok(_) => {}
                Err(PostErr::Unreachable(e)) => {
                    // Persisted in the db meta table; `atr serve` reads it at start.
                    Shared::open(path)?.set_intake_paused(pause);
                    eprintln!("atr serve not reachable ({e}); saved for the next start");
                }
                Err(PostErr::Refused(e)) => return Err(e),
            }
            println!("intake {}", if pause { "paused" } else { "resumed" });
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Ui { print } => {
            let target = atr::ui::target(&path);
            println!("{}", atr::ui::run(&target, print));
            if print {
                // stdout stays the bare address for scripts.
                eprintln!("{}", target.explain());
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Skills {
            cmd: SkillsCmd::Install,
        } => {
            match atr::skill::install_default()? {
                Some(msg) => print!("{msg}"),
                None => anyhow::bail!("HOME not set; set ATR_SKILL_HOME"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Upgrade {
            version,
            force,
            no_restart,
            follow_hub,
        } => {
            if follow_hub {
                let v = version.as_deref().unwrap_or_default();
                println!("{}", atr::follow_hub::upgrade_cmd(&path, v)?);
                return Ok(ExitCode::SUCCESS);
            }
            let msg = atr::upgrade::upgrade(version.as_deref(), force, no_restart, &path)?;
            println!("{msg}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Rollback { yes, dry_run } => {
            if let Some(code) = confirm_or_stop(
                "atr rollback",
                "would restore the previous binary, config, and database, then restart services",
                yes,
                dry_run,
            )? {
                return Ok(code);
            }
            let msg = atr::upgrade::rollback(&path)?;
            println!("{msg}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Reset { yes, dry_run } => {
            let cfg = load_config(&path).ok();
            let home = atr::service::home_dir();
            let skill_home = atr::skill::skill_home().unwrap_or_else(|| home.clone());
            // Uninstall stops the worker and the hub; a host that has only
            // the hub service installed still needs it.
            let pair = atr::service::Pair::for_config(&atr::default_config_path());
            let mut service_file = pair.file(atr::service::Kind::Worker);
            if !service_file.exists() && pair.file(atr::service::Kind::Hub).exists() {
                service_file = pair.file(atr::service::Kind::Hub);
            }
            let plan = atr::reset::plan(&home, &skill_home, &service_file, &path, cfg.as_ref());
            print!("{}", atr::reset::render(&plan));
            if dry_run {
                println!("dry run: nothing changed");
                return Ok(ExitCode::SUCCESS);
            }
            let tty = std::io::stdin().is_terminal();
            if atr::reset::confirm_mode(yes, dry_run, tty)? == atr::reset::Confirm::Ask {
                use std::io::{BufRead, Write};
                print!("Proceed with full reset? [y/N] ");
                std::io::stdout().flush()?;
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                if !atr::reset::answer_is_yes(&line) {
                    println!("aborted; nothing changed");
                    return Ok(ExitCode::FAILURE);
                }
            }
            println!("{}", atr::reset::execute(&plan, atr::service::uninstall)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Service { cmd } => run_service_cmd(path, cmd),
        Cmd::Logs { follow, task } => {
            let cfg = load_config(&path)?;
            atr::upgrade::follow_logs(&cfg, follow, task.as_deref())?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Github {
            cmd: GithubCmd::Token { cmd },
        } => {
            let text = match cmd {
                GithubTokenCmd::Set { owner, env_var } => {
                    let tok =
                        atr::gh_token_cli::read_secret(&format!("GitHub token for {owner}: "))?;
                    atr::gh_token_cli::set(&path, &owner, env_var.as_deref(), &tok)?
                }
                GithubTokenCmd::List => atr::gh_token_cli::list(&path)?,
                GithubTokenCmd::Remove {
                    owner,
                    yes,
                    dry_run,
                } => {
                    let preview = format!("would remove the GitHub token mapping for {owner}");
                    if let Some(code) =
                        confirm_or_stop("atr github token remove", &preview, yes, dry_run)?
                    {
                        return Ok(code);
                    }
                    atr::gh_token_cli::remove(&path, &owner)?
                }
            };
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Slack { cmd } => {
            let SlackCmd::Test = cmd;
            let (text, ok) = atr::slack::check::test(&path)?;
            print!("{text}");
            Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Cmd::Telegram { cmd } => {
            let text = match cmd {
                TelegramCmd::Setup => atr::telegram_setup::setup_interactive(&path)?,
                TelegramCmd::Test => atr::telegram_setup::test(&path)?,
            };
            print!("{text}");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Print `preview`, then the same confirm rules as `atr reset`.
/// `Ok(None)` means proceed. `Ok(Some(code))` means stop (dry-run or abort).
fn confirm_or_stop(cmd: &str, preview: &str, yes: bool, dry_run: bool) -> Result<Option<ExitCode>> {
    println!("{preview}");
    if dry_run {
        println!("dry run: nothing changed");
        return Ok(Some(ExitCode::SUCCESS));
    }
    let tty = std::io::stdin().is_terminal();
    if atr::reset::confirm_named(cmd, yes, dry_run, tty)? == atr::reset::Confirm::Ask {
        use std::io::{BufRead, Write};
        print!("Proceed? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !atr::reset::answer_is_yes(&line) {
            println!("aborted; nothing changed");
            return Ok(Some(ExitCode::FAILURE));
        }
    }
    Ok(None)
}

fn read_body(body: Option<String>, file: Option<PathBuf>) -> Result<String> {
    if let Some(b) = body {
        return Ok(b);
    }
    if let Some(p) = file {
        return std::fs::read_to_string(p).map_err(Into::into);
    }
    if !std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        if !s.trim().is_empty() {
            return Ok(s);
        }
    }
    bail!("provide --body, --body-file, or pipe stdin")
}

/// `atr submit KEY -`: the message is all of stdin, which must not be empty.
fn read_stdin_body() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    if s.trim().is_empty() {
        bail!("`atr submit KEY -` read an empty message from stdin");
    }
    Ok(s)
}

const COMMAND_AREAS: &str = "\
Commands by area:
  Setup: init, doctor, config, providers, driver, skills, service, logs, upgrade, rollback, reset, gc, selfheal
  Run: add, submit, ask, tui, message, serve, mcp, status, tasks, usage, slots, cancel, retry, repair, pause, resume, ui
  Machines: repos, worker, hub
  GitHub and chat: github, telegram, slack, shadow, lessons, compare, triage";

const INIT_EXAMPLES: &str = "\
Examples:
  atr init
  atr init --yes";

const ADD_EXAMPLES: &str = "\
Examples:
  atr add \"what is 2+2?\"
  atr add --repo example/app-repo \"fix the footer\"";

const STATUS_EXAMPLES: &str = "\
Examples:
  atr status
  atr status --watch";

const TASKS_EXAMPLES: &str = "\
Examples:
  atr tasks
  atr tasks demo-1";

const DOCTOR_EXAMPLES: &str = "\
Examples:
  atr doctor
  atr doctor --json";

const SUBMIT_EXAMPLES: &str = "\
Examples:
  atr submit my-task \"also fix the footer\"
  atr submit my-task --body \"also fix the footer\"
  atr submit my-task --body-file note.md
  echo \"also fix the footer\" | atr submit my-task -";

fn run_lessons_cmd(path: PathBuf, cmd: LessonsCmd) -> Result<ExitCode> {
    let shared = Shared::open(path.clone())?;
    let cfg = atr::util::read_or_recover(&shared.config).clone();
    let repo_name = |r: &str| -> String {
        cfg.resolve_repo_filter(r)
            .map(|e| e.name)
            .unwrap_or_else(|| r.trim().to_string())
    };
    match cmd {
        LessonsCmd::List { repo, json } => {
            let repo = repo.as_deref().map(repo_name);
            let rows = shared.db.list_lessons(repo.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                print!("{}", atr::lessons::list_text(&rows));
            }
        }
        LessonsCmd::Add { repo, text } => {
            let Some(entry) = cfg.resolve_repo_filter(&repo) else {
                let names: Vec<String> =
                    cfg.effective_repos().into_iter().map(|r| r.name).collect();
                bail!("unknown repo {repo:?}; configured: {}", names.join(", "));
            };
            let env = atr::lessons::shadow_env_values(&path);
            let id = atr::lessons::add(
                &shared.db,
                &cfg,
                &env,
                &atr::db::NewLesson {
                    repo: &entry.name,
                    text: &text,
                    signal: "manual",
                    ..Default::default()
                },
                atr::lessons::MAX_MANUAL_CHARS,
            )?;
            println!("added lesson #{id} for {}", entry.name);
            if !entry.lessons.unwrap_or(cfg.lessons.enabled) {
                println!(
                    "note: lessons are off for {}; turn on with `atr config set lessons.enabled true` or `lessons = true` in its [[repo]]",
                    entry.name
                );
            }
        }
        LessonsCmd::Clear {
            repo,
            id,
            yes,
            dry_run,
        } => {
            let name = repo_name(&repo);
            let rows = shared.db.list_lessons(Some(&name))?;
            let n = match id {
                Some(id) => rows.iter().filter(|r| r.id == id).count(),
                None => rows.len(),
            };
            let preview = format!("would remove {n} lesson(s) from {name}");
            if let Some(code) = confirm_or_stop("atr lessons clear", &preview, yes, dry_run)? {
                return Ok(code);
            }
            let n = shared.db.clear_lessons(&name, id)?;
            println!("removed {n} lesson(s) from {name}");
        }
        LessonsCmd::Pin { id } | LessonsCmd::Unpin { id } => {
            let pin = matches!(cmd, LessonsCmd::Pin { .. });
            if !shared.db.set_lesson_pinned(id, pin)? {
                bail!("no lesson #{id}");
            }
            println!("{} lesson #{id}", if pin { "pinned" } else { "unpinned" });
        }
        LessonsCmd::Export { repo } => {
            let name = repo_name(&repo);
            let rows = shared.db.list_lessons(Some(&name))?;
            print!("{}", atr::lessons::export_markdown(&name, &rows));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_service_cmd(path: PathBuf, cmd: ServiceCmd) -> Result<ExitCode> {
    let cfg = load_config(&path).ok();
    let pair = atr::service::Pair::for_config(&path);
    let msg = match cmd {
        ServiceCmd::Install {
            role,
            dry_run,
            force,
            legacy_label,
        } => atr::service::install_cmd(
            cfg.as_ref(),
            &path,
            &atr::service::InstallOpts {
                role,
                legacy_label,
                force,
                dry_run,
            },
        )?,
        ServiceCmd::Upgrade { dry_run, force } => {
            atr::service::upgrade_cmd(&path, atr::service::UpgradeOpts { force, dry_run })?
        }
        ServiceCmd::Uninstall { only, yes, dry_run } => {
            let which = match only {
                Some(k) => format!("{k:?}").to_ascii_lowercase(),
                None => "worker and hub".to_string(),
            };
            let preview = format!("would stop and remove the {which} service");
            if let Some(code) = confirm_or_stop("atr service uninstall", &preview, yes, dry_run)? {
                return Ok(code);
            }
            atr::service::uninstall_with_ops(&pair, only, &atr::service::SystemOps)?
        }
        ServiceCmd::Restart { only, force } => {
            atr::service::restart_cmd(&path, atr::service::RestartOpts { only, force })?
        }
        ServiceCmd::Unsplit { force } => {
            atr::split::rollback(&pair, force, &atr::service::SystemOps)?
        }
        ServiceCmd::MoveBot { to, dry_run } => {
            // Lines are printed as they happen: the move waits for
            // the services in between.
            let done = atr::bot_move::move_bot(
                &pair,
                to,
                atr::bot_move::MoveOpts {
                    dry_run,
                    ..Default::default()
                },
                &mut |line| println!("{line}"),
            )?;
            return Ok(if done.warned {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }
    };
    println!("{msg}");
    Ok(ExitCode::SUCCESS)
}

async fn run_triage_cmd(path: PathBuf, cmd: TriageCmd) -> anyhow::Result<ExitCode> {
    use atr::triage;
    match cmd {
        TriageCmd::Run {
            repo,
            issue,
            labels,
            key,
            provider,
        } => {
            let shared = open_after_init(path, "atr triage run").await?;
            let cfg = atr::util::read_or_recover(&shared.config).clone();
            atr::task::validate_overrides(&cfg, provider.as_deref(), None, &[] as &[String])?;
            let entry = cfg
                .resolve_repo_filter(&repo)
                .ok_or_else(|| anyhow::anyhow!("unknown repo {repo}"))?;
            if entry.github.is_empty() {
                anyhow::bail!("repo {repo} has no github owner/name");
            }
            let labels: Vec<String> = if labels.is_empty() {
                triage::DEFAULT_LABELS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                labels
            };
            let (text, title) = triage::build_prompt(&cfg, &repo, issue, &labels)?;
            let spec = triage::format_spec(&entry.github, issue, &labels);
            let mut claim_guard = None;
            let key = match key {
                Some(k) => k,
                None => {
                    let k = atr::task::allocate_key(&shared.db, &cfg.task_key_prefix, &title)?;
                    claim_guard = Some(atr::db::KeyClaimGuard::new(&shared.db, k.clone()));
                    k
                }
            };
            let repo_path = entry.path.display().to_string();
            let auth = atr::mcp::auth_header(&cfg.mcp);
            if let Ok(status) = http_create(HttpCreateReq {
                listen: &cfg.listen,
                auth: auth.as_deref(),
                key: &key,
                body: &text,
                repo: Some(&repo_path),
                workspace: Some(atr::task::WorkspaceKind::Git.as_str()),
                output: Some(atr::task::OutputKind::Triage.as_str()),
                output_spec: Some(&spec),
                title: title.as_str(),
                provider: provider.as_deref(),
                model: None,
                as_dir: false,
                needs: &[],
                after: &[],
                check_only: false,
                labels: &[],
                run_timeout: None,
                stall_resumes: None,
                overflow_on_cap: None,
                loop_flows: None,
                pr: None,
                liveness_paths: None,
                target_branch: None,
            }) {
                if matches!(status, 200 | 202) {
                    if let Some(g) = claim_guard.as_mut() {
                        g.keep();
                    }
                }
                println!("{key}");
                return Ok(match status {
                    200 => ExitCode::SUCCESS,
                    202 => ExitCode::from(EX_TEMPFAIL as u8),
                    _ => ExitCode::from(1),
                });
            }
            drop(cfg);
            let body = format!("# {title}\n\n{text}");
            shared.submit_with(
                &key,
                &body,
                "cli",
                Some(&repo_path),
                None,
                false,
                false,
                atr::SubmitOpts {
                    workspace_kind: Some(atr::task::WorkspaceKind::Git.as_str().into()),
                    output_kind: Some(atr::task::OutputKind::Triage.as_str().into()),
                    output_spec: Some(spec),
                    source_kind: Some("cli".into()),
                    title: Some(title),
                    allow_empty_repo: false,
                    provider_hint: provider,
                    needs: Vec::new(),
                    after: Vec::new(),
                    agent: None,
                    check_only: false,
                    ..Default::default()
                },
            )?;
            if let Some(g) = claim_guard.as_mut() {
                g.keep();
            }
            println!("{key}");
            Ok(ExitCode::SUCCESS)
        }
        TriageCmd::List { all, json } => {
            let cfg = load_config(&path)?;
            let items: Vec<_> = triage::list(&triage::store_dir(&cfg))?
                .into_iter()
                .filter(|s| all || s.status == "pending")
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else if items.is_empty() {
                println!("no {}triage suggestions", if all { "" } else { "pending " });
            } else {
                for s in &items {
                    println!("{}", triage::render_line(s));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        TriageCmd::Show { id } => {
            let cfg = load_config(&path)?;
            print!(
                "{}",
                triage::render_full(&triage::load(&triage::store_dir(&cfg), &id)?)
            );
            Ok(ExitCode::SUCCESS)
        }
        TriageCmd::Approve {
            id,
            label,
            comment,
            no_comment,
        } => {
            let cfg = load_config(&path)?;
            let s = triage::approve(
                &cfg,
                &id,
                &triage::ApproveOpts {
                    label,
                    comment,
                    no_comment,
                },
            )?;
            println!("approved {}", triage::render_line(&s));
            Ok(ExitCode::SUCCESS)
        }
        TriageCmd::Reject { id } => {
            let cfg = load_config(&path)?;
            let s = triage::reject(&cfg, &id)?;
            println!("rejected {}", triage::render_line(&s));
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    #[test]
    fn bare_session_flags_parse_as_tui() {
        let cli = Cli::try_parse_from(["atr", "--repo", "demo"]).expect("atr --repo demo");
        assert!(cli.cmd.is_none(), "bare atr is not a subcommand");
        assert_eq!(cli.sess.repo.as_deref(), Some("demo"));
        match command_or_tui(cli.cmd, cli.sess) {
            Cmd::Tui { prompt, sess } => {
                assert!(prompt.is_none());
                assert_eq!(sess.repo.as_deref(), Some("demo"));
                assert!(sess.dir.is_none());
                assert!(!sess.new);
            }
            other => panic!("expected Tui, got {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "atr",
            "--dir",
            "/tmp/notes",
            "--provider",
            "grok",
            "--session",
            "work",
            "--new",
        ])
        .expect("bare session flags");
        assert_eq!(cli.sess.provider.as_deref(), Some("grok"));
        assert_eq!(cli.sess.session.as_deref(), Some("work"));
        assert_eq!(
            cli.sess.dir.as_deref(),
            Some(std::path::Path::new("/tmp/notes"))
        );
        assert!(cli.sess.new);
        assert!(cli.sess.repo.is_none());

        let cli = Cli::try_parse_from(["atr", "--repo", "."]).expect("atr --repo .");
        assert_eq!(cli.sess.repo.as_deref(), Some("."));

        let cli = Cli::try_parse_from(["atr", "tui", "--repo", "other"]).expect("atr tui --repo");
        match cli.cmd {
            Some(Cmd::Tui { sess, .. }) => {
                assert_eq!(sess.repo.as_deref(), Some("other"));
            }
            other => panic!("expected Tui subcommand, got {other:?}"),
        }
        assert!(
            cli.sess.repo.is_none(),
            "subcommand --repo stays on tui, not the unused top-level flatten"
        );
    }

    #[test]
    fn ignored_flags_fail_and_enums_are_closed() {
        let err = usage_json_applies(false, true).unwrap_err().to_string();
        assert!(err.contains("--plan"), "{err}");
        assert!(usage_json_applies(true, true).is_ok());
        let err = slots_json_applies(true, true).unwrap_err().to_string();
        assert!(err.contains("release"), "{err}");
        let cli = Cli::try_parse_from(["atr", "--session", "work", "status"]).unwrap();
        let err = reject_session_flags(&cli.cmd, &cli.sess)
            .unwrap_err()
            .to_string();
        assert!(err.contains("atr tui"), "{err}");
        assert!(Cli::try_parse_from(["atr", "usage", "--by", "week"]).is_err());
        assert!(Cli::try_parse_from(["atr", "add", "--output", "nope", "hi"]).is_err());
        let cli = Cli::try_parse_from(["atr", "add", "--output", "issue-comment", "hi"]).unwrap();
        match cli.cmd {
            Some(Cmd::Add { output, .. }) => assert_eq!(output, Some(CliOutput::IssueComment)),
            other => panic!("expected Add, got {other:?}"),
        }
        let chain = anyhow::anyhow!("root").context("outer");
        let short = format_cli_error(&chain, false);
        assert_eq!(short, "outer");
        assert!(format_cli_error(&chain, true).contains("root"));
        let mut help = Cli::command();
        let add = help
            .find_subcommand_mut("add")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(add.contains("Exit 75"), "{add}");
    }

    #[test]
    fn bare_unknown_flag_still_rejected() {
        let err = Cli::try_parse_from(["atr", "--nope"]).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unexpected argument") || msg.contains("--nope"),
            "{msg}"
        );
    }

    #[test]
    fn destructive_commands_take_yes_and_dry_run() {
        let cases = [
            ["atr", "gc", "--dry-run", "--yes", "", ""].as_slice(),
            ["atr", "rollback", "--dry-run", "--yes", "", ""].as_slice(),
            ["atr", "tasks", "rm", "demo-1", "--yes", "--dry-run"].as_slice(),
            ["atr", "lessons", "clear", "--repo", "app", "--yes"].as_slice(),
            ["atr", "github", "token", "remove", "example", "--dry-run"].as_slice(),
            ["atr", "service", "uninstall", "--yes", "--dry-run", ""].as_slice(),
        ];
        for args in cases {
            let args: Vec<&str> = args.iter().copied().filter(|s| !s.is_empty()).collect();
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{}: {e}", args.join(" ")));
        }
        let err = atr::reset::confirm_named("atr tasks rm", false, false, false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("atr tasks rm") && msg.contains("--yes"),
            "{msg}"
        );
    }

    #[test]
    fn root_help_lists_commands_by_area() {
        let help = Cli::try_parse_from(["atr", "--help"])
            .unwrap_err()
            .to_string();
        assert!(help.contains("Commands by area:"), "{help}");
        assert!(
            help.contains("Setup:") && help.contains("selfheal"),
            "{help}"
        );
        assert!(help.contains("Run:") && help.contains("submit"), "{help}");
        assert!(
            help.contains("Machines:") && help.contains("worker"),
            "{help}"
        );
        assert!(
            help.contains("GitHub and chat:") && help.contains("triage"),
            "{help}"
        );
        // The normal command list stays, so existing names are still in --help.
        assert!(help.contains("init"), "{help}");
    }

    #[test]
    fn used_commands_include_examples() {
        for (args, needle) in [
            (["atr", "init", "--help"], "atr init --yes"),
            (["atr", "add", "--help"], "atr add \"what is 2+2?\""),
            (["atr", "status", "--help"], "atr status --watch"),
            (["atr", "tasks", "--help"], "atr tasks demo-1"),
            (["atr", "doctor", "--help"], "atr doctor --json"),
        ] {
            let help = Cli::try_parse_from(args).unwrap_err().to_string();
            assert!(
                help.contains(needle),
                "{} missing {needle}\n{help}",
                args.join(" ")
            );
        }
    }

    #[test]
    fn status_watch_conflicts_with_json() {
        let err = Cli::try_parse_from(["atr", "status", "--watch", "--json"]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--watch") && msg.contains("--json"), "{msg}");
    }

    #[test]
    fn submit_takes_the_message_as_second_argument() {
        let cli = Cli::try_parse_from(["atr", "submit", "k-1", "fix the footer"]).expect("submit");
        match cli.cmd {
            Some(Cmd::Submit {
                key,
                message,
                body,
                body_file,
                ..
            }) => {
                assert_eq!(key, "k-1");
                assert_eq!(message.as_deref(), Some("fix the footer"));
                assert!(body.is_none() && body_file.is_none());
            }
            other => panic!("expected Submit, got {other:?}"),
        }
    }

    #[test]
    fn submit_refuses_two_message_sources() {
        for args in [
            &["atr", "submit", "k-1", "msg", "--body", "b"][..],
            &["atr", "submit", "k-1", "msg", "--body-file", "f.md"][..],
            &["atr", "submit", "k-1", "--body", "b", "--body-file", "f.md"][..],
        ] {
            let msg = Cli::try_parse_from(args).unwrap_err().to_string();
            assert!(msg.contains("cannot be used with"), "{args:?}: {msg}");
        }
    }

    #[test]
    fn submit_help_says_where_the_message_goes() {
        let mut cmd = Cli::command();
        let help = cmd
            .find_subcommand_mut("submit")
            .expect("submit")
            .render_long_help()
            .to_string();
        for want in [
            "[MESSAGE]",
            "--body <BODY>",
            "Give exactly one of MESSAGE",
            "--body-file <BODY_FILE>",
            "Read the message text from this file",
            "atr submit my-task \"also fix the footer\"",
        ] {
            assert!(help.contains(want), "missing {want:?} in:\n{help}");
        }
    }

    #[test]
    fn slots_parses_list_and_release() {
        let cli = Cli::try_parse_from(["atr", "slots", "--json"]).expect("slots");
        match cli.cmd {
            Some(Cmd::Slots { json, cmd: None }) => assert!(json),
            other => panic!("expected Slots, got {other:?}"),
        }
        let cli =
            Cli::try_parse_from(["atr", "slots", "release", "gh-1", "gh-2"]).expect("release");
        match cli.cmd {
            Some(Cmd::Slots {
                cmd: Some(SlotsCmd::Release { targets }),
                ..
            }) => assert_eq!(targets, vec!["gh-1", "gh-2"]),
            other => panic!("expected Slots Release, got {other:?}"),
        }
        assert!(Cli::try_parse_from(["atr", "slots", "release"]).is_err());
    }

    #[test]
    fn selfheal_status_parses() {
        let cli = Cli::try_parse_from(["atr", "selfheal", "status", "--json"]).expect("selfheal");
        match cli.cmd {
            Some(Cmd::Selfheal {
                cmd: SelfhealCmd::Status { json },
            }) => assert!(json),
            other => panic!("expected Selfheal Status, got {other:?}"),
        }
    }

    #[test]
    fn status_flags_parse() {
        let cli = Cli::try_parse_from([
            "atr",
            "status",
            "--failed",
            "--running",
            "--since",
            "7d",
            "--limit",
            "0",
            "--check",
        ])
        .expect("status flags");
        match cli.cmd {
            Some(Cmd::Status {
                failed,
                running,
                waiting,
                done,
                since,
                limit,
                watch,
                all,
                check,
                json,
                ..
            }) => {
                assert!(failed && running && check);
                assert!(!waiting && !done && !all && !json);
                assert_eq!(since, Some(std::time::Duration::from_secs(7 * 86400)));
                assert_eq!(limit, Some(0));
                assert!(watch.is_none());
            }
            other => panic!("expected Status, got {other:?}"),
        }
        let cli =
            Cli::try_parse_from(["atr", "status", "--watch"]).expect("status --watch default");
        match cli.cmd {
            Some(Cmd::Status { watch, .. }) => assert_eq!(watch, Some(2)),
            other => panic!("expected Status, got {other:?}"),
        }
    }
}
