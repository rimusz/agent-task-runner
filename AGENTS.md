# AGENTS.md

Working on the atr source? Read `skills/atr-dev/SKILL.md` first: repo map, build/test/lint, how to add config keys, CLI commands and dashboard changes, PR flow and the release rule.

Short version:

- `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all -- --test-threads=4`
- Dashboard stays read-only; never expose secret values. `plan_usage` (`src/plan_usage.rs`) uses strict URL allow-lists (no redirects) and must not log or store session tokens. Task notifies: Telegram and optional `[notify.tincan]`.
- Keep `skills/atr/SKILL.md` and `plugins/atr-operator/skills/atr/SKILL.md` identical (`sh tests/skills-sync.sh`).
- This repo is public: no internal names, hosts, tailnet names, IPs, home paths, chat ids, tokens or internal rule ids in code, docs, tests, commits or PR text. Use neutral examples (`host-a`, `example/app-repo`, `<chat-id>`, `/home/user`). `sh tests/public-hygiene.sh` checks tracked files (CI runs it); `--stdin` checks a commit message or PR body. Names go in the untracked `.public-hygiene.local`, never in the repo.
- PR to `main`, merge on green CI, no force-push, never delete `main`.
- Release only when the owner asks, only after `main` HEAD CI is green, via `release.yml` `bump=patch`.

Operating an installed atr (not developing it) uses `skills/atr/SKILL.md`.
