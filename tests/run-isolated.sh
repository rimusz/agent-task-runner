#!/bin/sh
# Cargo starts every test binary through this script (`runner` in
# .cargo/config.toml), so a test run cannot reach the user's real home (#229).
#
#   usage: run-isolated.sh <binary> [args...]
#
# - HOME is a new empty folder, removed afterwards. atr keeps its state under
#   ~ (config, state db, pid file, backups, logs). With the real HOME, a test
#   that leaves `state_db` unset finds the pid file of the live `atr serve`
#   and sends it SIGHUP, and a doctor test opens the live state db.
# - README.md must be the same after the run, and the fake agent's litter
#   files (ATR_A.md, ...) must not appear in the checkout. A test binary
#   that breaks this fails, even when all its tests passed.
#
# `cargo run` goes through this script too. It starts the binary named `atr`,
# which is passed on untouched. Everything else is a test binary (`atr-<hash>`,
# `e2e-<hash>`, ...) and is isolated. ATR_TEST_RUNNER=1 tells a test that it
# was started this way. ATR_SIMCTL=off keeps a test's iOS proof lane away
# from the host's real simulators (the idle shutdown, src/devices/sim.rs), and
# ATR_ADB=off its Android lane from the real emulators (src/devices/emu.rs).
set -u

if [ "$#" -eq 0 ]; then
    echo "usage: run-isolated.sh <binary> [args...]" >&2
    exit 2
fi
case "$(basename "$1")" in
    atr) exec "$@" ;;
esac

root=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)

# README.md content, plus which litter files exist.
snapshot() {
    if [ -f "$root/README.md" ]; then
        cksum < "$root/README.md"
    fi
    for f in ATR_A.md ATR_B.md ATR_NEW.md NOTES.md; do
        if [ -e "$root/$f" ]; then
            echo "$f"
        fi
    done
}

home=$(mktemp -d "${TMPDIR:-/tmp}/atr-test-home.XXXXXX") || exit 1
cleanup() {
    rm -rf "$home" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

before=$(snapshot)
HOME="$home" ATR_TEST_RUNNER=1 ATR_SIMCTL=off ATR_ADB=off "$@"
rc=$?
after=$(snapshot)

if [ "$before" != "$after" ]; then
    echo "FAIL: $1 changed README.md or left ATR_A.md, ATR_B.md, ATR_NEW.md or NOTES.md in $root." >&2
    echo "      A test must write only into its own temp dir (#229). Undo it with: git checkout -- README.md" >&2
    if [ "$rc" -eq 0 ]; then
        rc=1
    fi
fi
exit "$rc"
