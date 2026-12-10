# AGENTS.md

Working on the atr source? Read `skills/atr-dev/SKILL.md` first: repo map, build/test/lint, how to add config keys, CLI commands and dashboard changes, PR flow and the release rule.

Short version:

- `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all -- --test-threads=4`
- Dashboard stays read-only; never expose secret values. `plan_usage` (`src/plan_usage.rs`) uses strict URL allow-lists (no redirects) and must not log or store session tokens. Task notifies: Telegram and optional `[notify.tincan]`.
- Keep `skills/atr/SKILL.md` and `plugins/atr-operator/skills/atr/SKILL.md` identical (`sh tests/skills-sync.sh`).
- This repo is public: no internal names, hosts, tailnet names, IPs, home paths, chat ids, tokens or internal rule ids in code, docs, tests, commits or PR text. Use neutral examples (`host-a`, `example/app-repo`, `<chat-id>`, `/home/user`). `sh tests/public-hygiene.sh` checks tracked files (CI runs it); `--stdin` checks a commit message or PR body. Names go in the untracked `.public-hygiene.local`, never in the repo.
- PR to `main`, merge on green CI, no force-push, never delete `main`.
- Release only when the owner asks, only after `main` HEAD CI is green, via `release.yml` `bump=patch`.

## No internal information in this public repo

This repository is public. Everything written to it counts: issues, pull requests, comments, commits, code, tests, docs and release notes. Never write:

- Lab host names or tailnet DNS names (anything under `*.ts.net`).
- Tailnet addresses (IPv4 in `100.64.0.0/10`).
- Local account names or home folders such as `/Users/<name>` or `/home/<name>`.
- Internal rule ids of the form `E-<WORDS>-<digits>`.
- Internal relay or messaging-bus details: addresses, ports, membership.
- Private repository names, or content copied from their issues and pull requests.
- Database project refs, URLs or hashes.
- Internal dashboards and their ports.
- Email addresses, tokens and keys.
- Anything about the owner's employer.

Use generic terms instead: "worker host A", "the lab", `host-a`, `example/app-repo`, `<chat-id>`, `/home/user`. Bot and crew names are not internal, and labels named after them (`bot:*`, `merged-by:*`) stay as they are.

`sh tests/public-hygiene.sh` checks tracked files (CI runs it) and `--stdin` checks a commit message or pull request body; real names to catch go one regex per line in the untracked `.public-hygiene.local`, never in the repo. Text atr itself posts or commits (pull request titles and bodies, commit messages, issue and review-lane comments, hub comments and commit statuses) goes through `public_text::scrub` (`src/public_text.rs`); new public output must too, and its test runs the generated bodies through the same check.

Operating an installed atr (not developing it) uses `skills/atr/SKILL.md`.
