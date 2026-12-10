#!/bin/sh
# LaunchAgent / systemd entrypoint: load secrets from shadow.env, then exec atr serve.
# Tokens never belong in the plist, unit file, or config.toml.
# `atr init` / `atr service install` replace __ATR_BIN__ with the real binary.
set -eu
# launchd appends stderr to the file named in ATR_BOOT_LOG (the plist sets it
# to its StandardErrorPath) and never rotates it. Over 1 MiB: keep the last
# 1 MiB in <file>.1 and start the file again. `atr serve` does the same while
# it runs; this covers a service that cannot start atr at all.
boot_log="${ATR_BOOT_LOG:-}"
if [ -n "$boot_log" ] && [ -f "$boot_log" ]; then
  boot_size=$(wc -c <"$boot_log" 2>/dev/null | tr -d ' ' || true)
  case "$boot_size" in
    '' | *[!0-9]*) boot_size=0 ;;
  esac
  if [ "$boot_size" -gt 1048576 ]; then
    tail -c 1048576 "$boot_log" >"$boot_log.1" 2>/dev/null || true
    : >"$boot_log" || true
  fi
fi
env_file="${HOME}/.config/atr/shadow.env"
if [ -f "$env_file" ]; then
  set -a
  # shellcheck disable=SC1090
  . "$env_file"
  set +a
fi
# Host-local environment atr does not manage (JAVA_HOME, ADB_LIBUSB,
# TINCAN_CONFIG, extra PATH, ...). Keep those lines in serve-env.sh: this
# launcher is rewritten by `atr service install` and `atr upgrade`.
host_env="${HOME}/.config/atr/serve-env.sh"
if [ -f "$host_env" ]; then
  set -a
  # shellcheck disable=SC1090
  . "$host_env"
  set +a
fi
if [ -n "${ATR_BIN:-}" ] && [ -x "${ATR_BIN}" ]; then
  exec "$ATR_BIN" serve "$@"
fi
if [ -x "__ATR_BIN__" ]; then
  exec "__ATR_BIN__" serve "$@"
fi
exec atr serve "$@"
