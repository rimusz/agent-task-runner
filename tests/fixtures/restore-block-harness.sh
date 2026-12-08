# shellcheck shell=sh
# Stand-ins for the restore block that `atr service upgrade` prints (#289).
# A test puts this text in front of the printed block and runs both in one
# shell, so the block's `launchctl`, `systemctl`, `sleep` and `cp` are the
# functions below. Nothing here reaches launchd or systemd.
#
#   W     a scratch folder: `calls` gets one line per call, `violations` one
#         line per thing the block must never do
#   LATE  how many `launchctl print` calls still find the job after the
#         bootout returned (0: the job was not loaded at all)
#   RC5   how many `launchctl bootstrap` calls fail with rc 5 before one works
#
# `$W/alive` exists while the old atr is still running and has its db open.
: > "$W/calls"
echo 0 > "$W/prints"
echo 0 > "$W/boots"
[ "$LATE" -gt 0 ] && : > "$W/alive"

launchctl() {
  echo "launchctl $*" >> "$W/calls"
  case "$1" in
  bootout)
    # Returns at once; the job leaves later (see `print`).
    [ -e "$W/alive" ] && return 0
    echo "Boot-out failed: 3: No such process" >&2
    return 3
    ;;
  print)
    if [ ! -e "$W/alive" ]; then
      echo "Could not find service \"${2##*/}\" in domain for user gui" >&2
      return 113
    fi
    _p=$(($(cat "$W/prints") + 1))
    echo "$_p" > "$W/prints"
    [ "$_p" -lt "$LATE" ] || rm -f "$W/alive"
    return 0
    ;;
  bootstrap)
    [ -e "$W/alive" ] && echo "bootstrap while the job was still loaded" >> "$W/violations"
    _b=$(($(cat "$W/boots") + 1))
    echo "$_b" > "$W/boots"
    [ "$_b" -gt "$RC5" ] && return 0
    echo "Bootstrap failed: 5: Input/output error" >&2
    return 5
    ;;
  *)
    echo "launchctl $* was not expected" >> "$W/violations"
    return 64
    ;;
  esac
}

# `systemctl --user stop` returns when the unit has stopped.
systemctl() {
  echo "systemctl $*" >> "$W/calls"
  case "$2" in
  stop) rm -f "$W/alive" ;;
  start) [ -e "$W/alive" ] && echo "start while the unit was still running" >> "$W/violations" ;;
  *) echo "systemctl $* was not expected" >> "$W/violations" ;;
  esac
  return 0
}

sleep() { echo "sleep $*" >> "$W/calls"; }

cp() {
  [ -e "$W/alive" ] && echo "cp while the job was still loaded" >> "$W/violations"
  echo "cp" >> "$W/calls"
  command cp "$@"
}
