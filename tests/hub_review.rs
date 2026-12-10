//! `atr:review` end to end (#356), in process: a hub and one worker hand a
//! pull request over through the stateful fake `gh`. The worker serves its
//! real `/status` and runs its real GitHub poller; the review tasks do not
//! run (no scheduler), so the test writes what a finished turn leaves (the
//! task at rest and its verdict) and the hub's commit statuses are read back
//! with `gh api repos/<repo>/commits/<sha>/statuses`.

use atr::hub::{placement, router, Env, GhSeen, Hub, RealActions, RealGh, RealStatus};
use atr::Shared;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const APP_REPO: &str = "acme/app-repo";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

struct Node {
    shared: Arc<Shared>,
    status_url: String,
}

struct Gh(PathBuf);

impl Gh {
    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(&self.0).args(args).output().expect("fake gh");
        assert!(
            out.status.success(),
            "gh {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn labels(&self, repo: &str, n: i64) -> Vec<String> {
        let raw = self.run(&[
            "issue",
            "view",
            &n.to_string(),
            "--repo",
            repo,
            "--json",
            "labels",
        ]);
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut out: Vec<String> = v["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    }

    /// The newest state of `context` on `sha`, as GitHub's list shows it.
    fn status(&self, repo: &str, sha: &str, context: &str) -> Option<(String, String)> {
        let raw = self.run(&["api", &format!("repos/{repo}/commits/{sha}/statuses")]);
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        v.as_array()?
            .iter()
            .find(|s| s["context"] == context)
            .map(|s| {
                (
                    s["state"].as_str().unwrap().to_string(),
                    s["description"].as_str().unwrap().to_string(),
                )
            })
    }
}

fn install_gh(root: &Path) -> Gh {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh-hub.sh");
    let dest = root.join("gh");
    std::fs::copy(src, &dest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Gh(dest)
}

/// One atr with its own config, state db and port; only HTTP is served.
async fn node(root: &Path, name: &str, gh: &Gh, body: &str) -> Node {
    let dir = root.join(name);
    atr::worktree::init_sample_repo(&dir.join("app-repo")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let cfg_path = dir.join("config.toml");
    let d = dir.display().to_string();
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
[github]
enabled = true
cli = "{gh}"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{body}
"#,
            gh = gh.0.display(),
            body = body.replace("{dir}", &d),
        ),
    )
    .unwrap();
    let cfg = atr::load_config(&cfg_path).unwrap();
    let shared = Shared::from_config(cfg_path, cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = shared.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http)).await;
    });
    Node {
        shared,
        status_url: format!("http://{addr}/status"),
    }
}

struct Memos {
    placement: placement::Memo,
    router: router::Memo,
}

async fn hub_tick(hub: &Node, memos: &Arc<Memos>, gh: &Gh, intake: bool) {
    let s = hub.shared.clone();
    let memos = memos.clone();
    let gh = gh.0.display().to_string();
    tokio::task::spawn_blocking(move || {
        let c = s.config.read().unwrap().clone();
        let real_gh = RealGh {
            cfg: &c,
            config_path: &s.config_path,
            gh,
        };
        let status = RealStatus { shared: s.clone() };
        let act = RealActions {
            shared: s.clone(),
            cfg: c.clone(),
        };
        let h = Hub {
            cfg: &c,
            db: &s.db,
            env: Env {
                gh: &real_gh,
                status: &status,
                act: &act,
            },
            memo: &memos.placement,
            router_memo: &memos.router,
            gh_seen: GhSeen::default(),
        };
        if intake {
            h.intake_tick().unwrap();
        } else {
            h.outcome_tick().unwrap();
        }
    })
    .await
    .unwrap();
}

/// What a finished review turn leaves on the worker: the task at rest and
/// its verdict on the reviewed commit.
fn finish_review(n: &Node, key: &str, lane: &str, verdict: &str) {
    atr::lane_result::record(
        &n.shared,
        key,
        &atr::lane_result::LaneVerdict {
            lane: lane.into(),
            sha: SHA.into(),
            verdict: verdict.into(),
            passes: None,
            of: None,
        },
    );
    n.shared.db.set_status(key, "waiting").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn atr_review_queues_two_read_only_lanes_and_sets_their_statuses_on_the_head() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh = install_gh(root.path());
    let m1 = node(
        root.path(),
        "m1",
        &gh,
        &format!(
            "[[repo]]\nname = \"app-repo\"\npath = \"{{dir}}/app-repo\"\ngithub = \"{APP_REPO}\"\nlabel = \"atr:m1,atr:m1:ios,atr:m1:android,atr:m1:review-cli,atr:m1:review-agy\"\n"
        ),
    )
    .await;
    let hub = node(
        root.path(),
        "hub",
        &gh,
        &format!(
            r#"[[repo]]
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{APP_REPO}"
label = "atr:hub-only"
[hub]
enabled = true
notify_agent = "app-team"
repos = ["app-repo"]
intake_labels = ["atr:go", "atr:review"]
review_labels = ["atr:review"]
placement = false
[hub.router]
enabled = false
[[worker]]
name = "m1"
status_url = "{m1}"
"#,
            m1 = m1.status_url,
        ),
    )
    .await;
    let memos = Arc::new(Memos {
        placement: placement::Memo::new(),
        router: router::Memo::new(),
    });

    gh.run(&["seed", APP_REPO, "40", "atr:review,bug"]);
    gh.run(&["head", APP_REPO, "40", SHA]);
    hub_tick(&hub, &memos, &gh, true).await;

    // One edit: both review lanes on m1, the intake label gone.
    assert_eq!(
        gh.labels(APP_REPO, 40),
        vec!["atr:m1:review-agy", "atr:m1:review-cli", "bug"]
    );
    let lanes = hub.shared.db.hub_lanes_for(APP_REPO, 40).unwrap();
    assert_eq!(lanes.len(), 2, "{lanes:?}");
    assert!(lanes
        .iter()
        .all(|l| l.kind == "review" && l.head_sha == SHA));
    for ctx in ["atr/review-cli", "atr/review-agy"] {
        assert_eq!(gh.status(APP_REPO, SHA, ctx).unwrap().0, "pending", "{ctx}");
    }

    // The worker's own poller makes exactly the two read-only tasks.
    atr::github::poll_once(&m1.shared).await.unwrap();
    let mut keys: Vec<String> = m1
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .filter(|t| t.issue == Some(40))
        .map(|t| {
            assert_eq!(t.output_kind, "text", "{}", t.key);
            assert!(
                t.labels.starts_with("atr:review-"),
                "{}: {}",
                t.key,
                t.labels
            );
            t.key
        })
        .collect();
    keys.sort();
    assert_eq!(keys, ["app-repo-40-review-agy", "app-repo-40-review-cli"]);

    // The CLI review passes, the agy review asks for changes.
    finish_review(&m1, "app-repo-40-review-cli", "review-cli", "PASS");
    finish_review(&m1, "app-repo-40-review-agy", "review-agy", "CHANGES");
    hub_tick(&hub, &memos, &gh, false).await;
    assert_eq!(
        gh.status(APP_REPO, SHA, "atr/review-cli"),
        Some(("success".into(), "PASS".into()))
    );
    assert_eq!(
        gh.status(APP_REPO, SHA, "atr/review-agy"),
        Some(("failure".into(), "CHANGES".into()))
    );
    assert!(hub
        .shared
        .db
        .hub_lanes_for(APP_REPO, 40)
        .unwrap()
        .iter()
        .all(|l| l.state == "passed"));
}
