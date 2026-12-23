# Installing atr

Short version: see the [README](../README.md#install).

## Release files

Release binaries: `macos-arm64` (macOS Apple Silicon only), `linux-x86_64` (glibc), `linux-arm64` (glibc), `linux-x86_64-musl` (static, Alpine). Files are named `atr-<ver>-<platform>.tar.gz`. There is no Intel Mac build — on Intel macOS use `cargo install --git`.

## Manual install

```bash
ver=0.1.96
platform=macos-arm64   # or linux-x86_64 / linux-arm64 / linux-x86_64-musl
curl -fsSL -o /tmp/atr.tgz \
  "https://github.com/rimusz/agent-task-runner/releases/download/v${ver}/atr-${ver}-${platform}.tar.gz"
tar -xzf /tmp/atr.tgz -C /tmp
install -m 755 /tmp/atr ~/.local/bin/atr
```

Or from this repo: `cargo install --path .`

Building from source (`cargo install --path .` or `cargo install --git`) needs Rust 1.95 or newer (`rust-version` in Cargo.toml). Prebuilt release binaries need no Rust.

## `atr: command not found`

`install.sh` installs to `~/.local/bin` (or `ATR_BIN_DIR`); `cargo install` uses `~/.cargo/bin`. If that dir is not on `PATH`, the installer prints a one-line fix, and `atr doctor` warns `atr on PATH`. Fix (zsh: `~/.zshenv`; bash: `~/.bashrc`):

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshenv && exec $SHELL -l
```

## Signing in to the coding CLIs

Sign in to the CLIs you want (on a Mac, do this at the desktop so Cursor can use the login keychain):

Install Antigravity CLI with `curl -fsSL https://antigravity.google/cli/install.sh | bash` (`~/.local/bin/agy`). Legacy Gemini CLI (`kind = gemini`, Code Assist or a paid key): `npm install -g @google/gemini-cli` or `brew install gemini-cli`.

```bash
claude                 # Claude Code
grok                   # Grok Build
codex login            # Codex
agy                    # Antigravity CLI. Over SSH it prints a Google URL; paste the code back.
gemini                 # Legacy Gemini CLI (Login with Google), or set GEMINI_API_KEY
opencode auth login    # OpenCode (Kimi, Qwen, GLM, MiniMax, DeepSeek, …)
# Cursor: sign in to the Cursor app
```

Then:

```bash
atr init          # or: atr init --yes
atr doctor
```

`atr init` writes your config, finds the CLIs you already installed, lets you pick models, installs the user service, and runs doctor. `--yes` enables every detected **and signed-in** CLI. Same check later: `atr providers detect`. It does not overwrite existing files unless you pass `--force`. It will not replace a loaded `dev.atr.serve` job or install a service for a non-default `ATR_CONFIG`/`HOME` unless you pass `--force-service` (or `--no-service` to skip). For GitHub you also need `git` and `gh` — see [docs/GITHUB.md](GITHUB.md). Secrets are never printed.

## Arch, Omarchy and Asahi

**Arch / Omarchy.** The `linux-x86_64` or `linux-x86_64-musl` binary works. Or `pacman -S rust` and `cargo install --git https://github.com/rimusz/agent-task-runner`.

**Asahi** (Apple Silicon Mac running Linux). Use `linux-arm64`. Asahi uses 16K pages — if that binary does not run, build from source (`cargo install --git` or `cargo install --path .`).

## Hosts

**Hosts.** atr runs on:

- a local Mac (Apple Silicon),
- any Linux distro (the Linux build is a static musl binary),
- a cloud VM or headless server. Run `sudo loginctl enable-linger "$USER"` so the service keeps running after you log out.

The coding CLIs atr drives (Claude, Codex, Cursor, Grok, Gemini, OpenCode and others) must be installed and signed in on that same host.

## Headless Mac

A Mac that nobody sits at (a Mini reached over SSH or Screen Sharing) needs one thing a Mac you log in to does not: **automatic login**.

The two services, `dev.atr.serve` and `dev.atr.hub`, are LaunchAgents with `LimitLoadToSessionType = Aqua`. launchd loads them into the user's desktop session, because the coding CLIs keep their sign-in in the login keychain and only that session has it unlocked. After a reboot (a power cut, a macOS update) that session does not exist until the user logs in at the desktop. An SSH login does not count. Without automatic login nothing of atr runs after a reboot until someone logs in through the screen or Screen Sharing.

Check whether automatic login is on:

```bash
defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser
```

It prints the user name when it is on. When it is off it prints an error that the key does not exist (`Could not find key 'autoLoginUser' …`, on older macOS `The domain/default pair … does not exist`) and exits 1. Turn it on in System Settings, Users & Groups, "Automatically log in as", for the user that runs atr. macOS does not offer it while FileVault is on.

`atr doctor` reads the same key. With the services installed it prints a `desktop login` line: `ok` when automatic login is on for the user that runs atr, `warn` when it is off, set for another user, or cannot be read. On a Mac you log in to yourself the warning needs no fix: the services start when you log in.

The rest of running atr on a Mac without a screen (which commands work over SSH, what `launchctl bootstrap` errors mean) is in [Headless Mac over SSH](runbooks/HUB-MIGRATION.md#headless-mac-over-ssh).

**What a restart does to a running task.** When launchd stops the worker (a reboot, a logout, `atr service restart --force`) it sends SIGTERM. `atr serve` then stops the agent CLI of every running task, with its child processes, releases the runner lock and exits. The task's worktree stays as it is, with the commits and the uncommitted edits the agent made. launchd starts the worker again (`KeepAlive`; after a reboot, at the next desktop login), and at start atr queues such a task again on the same worktree and session: `atr status` shows `interrupted by atr restart; resuming`, and the agent's next turn begins with a note that it was interrupted. Not every interrupted task is resumed, so look at `atr status` after a restart: a task that was not resumed shows `failed` or `needs_attention`. When atr resumes and when it does not is in [CONFIG.md](CONFIG.md#serve-restart-recovery); `[restart] resume = false` turns the automatic resume off. atr's own commands (`atr upgrade`, `atr service restart`, `atr service install`, `atr service upgrade`) never restart a worker that has work unless you pass `--force`. Details: [HOW-IT-WORKS.md](HOW-IT-WORKS.md) and [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

## Full agent deploy prompt

Paste the prompt below into Claude Code, Codex, Cursor, or Grok on the machine that will run atr. The agent installs and configures atr end to end. **You** still sign in to each vendor CLI yourself; the prompt never asks for, handles, or prints API keys or tokens.

```
Deploy atr (https://github.com/rimusz/agent-task-runner) on this machine. Follow these steps in order. Never print, echo, log, or paste any secret, token, password, or API key. Never sign in to anything on my behalf.

1. Detect the platform with uname -s and uname -m, and whether this is a desktop session or a headless server/VM (no display, reached over SSH).
   - macOS arm64 -> platform macos-arm64. Intel Mac has no build: use cargo install --git instead.
   - Linux x86_64 glibc -> linux-x86_64; Linux x86_64 musl (Alpine) -> linux-x86_64-musl; Linux aarch64 -> linux-arm64.

2. Install the binary. Download atr-<ver>-<platform>.tar.gz from the latest GitHub release (verify the .sha256 if present), unpack it, and install it to ~/.local/bin/atr with mode 755. Create ~/.local/bin if needed and make sure it is on PATH (zsh: ~/.zprofile; bash: ~/.profile). If the download fails, fall back to: cargo install --git https://github.com/rimusz/agent-task-runner
   Confirm with: atr --version

3. Check the coding CLIs: atr providers detect
   It lists Claude Code, Grok Build, Cursor, Codex, Gemini CLI, OpenCode and others with version and signed-in status. Do NOT sign in for me. For each one that is installed but signed out, tell me the exact login command it prints and wait until I say I have done it. On macOS, "unverified (keychain locked)" over SSH is fine; Cursor must be signed in at the desktop. Antigravity login is `agy` (Google URL over SSH). Legacy Gemini login is `gemini` (Login with Google) or `GEMINI_API_KEY` set (doctor reports set/unset only).

4. Check GitHub access with gh auth status (it must show a logged-in account; never print the token). If not logged in, ask me to run gh auth login myself. Then run gh auth setup-git so git clone/push use the same token. A token is required for watching labels and posting comments; an SSH key is optional and only covers git.

5. Configure. Ask me whether I want to answer the setup questions myself (then hand me the terminal for: atr init) or accept defaults, which enables every detected and signed-in CLI:
   atr init --yes
   Never add --force unless I agree to overwrite an existing config.

6. Make sure the background service is installed and running (init normally does this already):
   atr service install
   This installs two services: a worker (dev.atr.serve / atr.service) that runs tasks and a hub (dev.atr.hub / atr-hub.service) that serves the dashboard and assigns work. On a host that is a worker of a hub on another machine, run instead: atr service install --role worker
   On headless Linux also run: sudo loginctl enable-linger "$USER" so they keep running after logout. On macOS the user must be logged in to the desktop (the LaunchAgents live in that session); on a Mac without a screen automatic login must be on, or atr stays down after a reboot (check: defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser prints the user name; atr doctor warns with "desktop login" when it is off). See "Headless Mac" in docs/INSTALL.md and docs/runbooks/HUB-MIGRATION.md#headless-mac-over-ssh.

7. Ask me which GitHub repos to watch, then add each one and list them:
   atr repos add <owner/name> --path <local-clone-path>
   atr repos list

8. Optional, only if I say yes: let this agent use it over MCP.
   - Local: register an MCP server named "atr" in your own MCP config with command "atr" and args ["mcp"].
   - Remote (over Tailscale): create a random token file ~/.config/atr/mcp.token with mode 0600 (for example: umask 077; openssl rand -hex 32 > ~/.config/atr/mcp.token), add an [mcp] section with enabled = true to the config, then restart:
     atr service restart
     Expose it with Tailscale Serve (tailscale serve --bg 7420) and point the remote client at https://<host>.<tailnet>.ts.net/mcp with the header "Authorization: Bearer ${ATR_MCP_TOKEN}". Never display the token value. Full steps: docs/REMOTE-ACCESS.md in the atr repo.

9. Run the health check and report:
   atr doctor
   Report: OS and target, binary path, version, which CLIs are enabled and signed in, GitHub status (logged in yes/no, setup-git done), service status, repos added, MCP setup (if any), and every doctor line marked warn or FAIL with a suggested fix.
```
