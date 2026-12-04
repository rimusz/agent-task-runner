#!/usr/bin/env bash
# Stateful gh stub for hub tests and staging: issues with labels live in files,
# `issue list` filters by label and `issue edit` moves labels, so a hub and its
# workers can hand work over through it without touching GitHub.
#
# State: $ATR_FAKE_GH_STATE, else gh-state/ next to this script.
#   <state>/<owner>__<repo>/<N>.labels   one label per line
#   <state>/<owner>__<repo>/<N>.title    optional
#   <state>/<owner>__<repo>/<N>.state    optional: CLOSED or MERGED (absent = OPEN)
#   <state>/gh.log                       every invocation
#   <state>/comments.log                 `issue comment` bodies
#
# Helpers (not gh commands):
#   fake-gh-hub.sh seed <owner/repo> <N> <label[,label...]> [title] [closed|merged]
#                                  (with a state: created already closed or merged)
#   fake-gh-hub.sh close <owner/repo> <N> [merged]   close it, or merge it;
#                                                    like GitHub, labels stay
#   fake-gh-hub.sh reopen <owner/repo> <N>
#   fake-gh-hub.sh show
#
# Like gh, `issue list` returns open issues only, and `issue view` reports
# `state` (OPEN, CLOSED or MERGED) for any number.
set -euo pipefail

SELF_DIR=$(cd "$(dirname "$0")" && pwd)
STATE="${ATR_FAKE_GH_STATE:-$SELF_DIR/gh-state}"
mkdir -p "$STATE"
printf '%s\n' "$*" >> "$STATE/gh.log"

lower() { printf '%s' "$1" | tr '[:upper:]' '[:lower:]'; }
repo_dir() { printf '%s/%s' "$STATE" "$(lower "$1" | sed 's|/|__|g')"; }

# Value of a `--flag value` pair in the arguments, empty when absent.
flag() {
  local want="$1" prev="" a
  shift
  for a in "$@"; do
    if [[ "$prev" == "$want" ]]; then
      printf '%s' "$a"
      return 0
    fi
    prev="$a"
  done
}

has_label() {
  local file="$1" want l
  want=$(lower "$2")
  while IFS= read -r l || [[ -n "$l" ]]; do
    if [[ "$(lower "$l")" == "$want" ]]; then return 0; fi
  done < "$file"
  return 1
}

labels_json() {
  local file="$1" out="" l
  while IFS= read -r l || [[ -n "$l" ]]; do
    [[ -z "$l" ]] && continue
    out="$out${out:+,}{\"name\":\"$l\"}"
  done < "$file"
  printf '[%s]' "$out"
}

state_of() {
  if [[ -f "$1/$2.state" ]]; then cat "$1/$2.state"; else printf 'OPEN'; fi
}

issue_json() {
  local dir="$1" n="$2" title="issue $2"
  if [[ -f "$dir/$n.title" ]]; then title=$(cat "$dir/$n.title"); fi
  printf '{"number":%s,"title":"%s","body":"dummy task","state":"%s","labels":%s}' \
    "$n" "$title" "$(state_of "$dir" "$n")" "$(labels_json "$dir/$n.labels")"
}

cmd="${1:-}"
sub="${2:-}"

if [[ "$cmd" == "seed" ]]; then
  dir=$(repo_dir "$2")
  mkdir -p "$dir"
  # State first: a poll between the two writes must not see it open.
  case "${6:-}" in
    merged) printf 'MERGED' > "$dir/$3.state" ;;
    closed) printf 'CLOSED' > "$dir/$3.state" ;;
    *) rm -f "$dir/$3.state" ;;
  esac
  printf '%s\n' "$4" | tr ',' '\n' > "$dir/$3.labels"
  if [[ -n "${5:-}" ]]; then printf '%s' "$5" > "$dir/$3.title"; fi
  exit 0
fi

if [[ "$cmd" == "close" || "$cmd" == "reopen" ]]; then
  dir=$(repo_dir "$2")
  if [[ ! -f "$dir/$3.labels" ]]; then
    echo "fake-gh-hub: no issue $3" >&2
    exit 1
  fi
  if [[ "$cmd" == "reopen" ]]; then
    rm -f "$dir/$3.state"
  elif [[ "${4:-}" == "merged" ]]; then
    printf 'MERGED' > "$dir/$3.state"
  else
    printf 'CLOSED' > "$dir/$3.state"
  fi
  exit 0
fi

if [[ "$cmd" == "show" ]]; then
  for f in "$STATE"/*/*.labels; do
    [[ -e "$f" ]] || continue
    repo=$(basename "$(dirname "$f")" | sed 's|__|/|')
    n=$(basename "$f" .labels)
    printf '%s#%s [%s]: %s\n' "$repo" "$n" "$(state_of "$(dirname "$f")" "$n")" "$(paste -sd, "$f")"
  done
  exit 0
fi

if [[ "$cmd" == "issue" && "$sub" == "list" ]]; then
  dir=$(repo_dir "$(flag --repo "$@")")
  label=$(flag --label "$@")
  out=""
  for f in "$dir"/*.labels; do
    [[ -e "$f" ]] || continue
    n=$(basename "$f" .labels)
    # gh lists open issues unless asked otherwise; atr always asks for open.
    if [[ "$(state_of "$dir" "$n")" != "OPEN" ]]; then continue; fi
    if has_label "$f" "$label"; then
      out="$out${out:+,}$(issue_json "$dir" "$n")"
    fi
  done
  printf '[%s]\n' "$out"
  exit 0
fi

if [[ "$cmd" == "issue" && "$sub" == "view" ]]; then
  dir=$(repo_dir "$(flag --repo "$@")")
  if [[ ! -f "$dir/$3.labels" ]]; then
    echo "fake-gh-hub: no issue $3" >&2
    exit 1
  fi
  issue_json "$dir" "$3"
  echo
  exit 0
fi

if [[ "$cmd" == "issue" && "$sub" == "edit" ]]; then
  dir=$(repo_dir "$(flag --repo "$@")")
  file="$dir/$3.labels"
  if [[ ! -f "$file" ]]; then
    echo "fake-gh-hub: no issue $3" >&2
    exit 1
  fi
  add=$(flag --add-label "$@")
  remove=$(flag --remove-label "$@")
  tmp="$file.tmp.$$"
  : > "$tmp"
  while IFS= read -r l || [[ -n "$l" ]]; do
    [[ -z "$l" ]] && continue
    keep=1
    IFS=',' read -r -a gone <<< "$remove"
    for r in "${gone[@]:-}"; do
      if [[ -n "$r" && "$(lower "$r")" == "$(lower "$l")" ]]; then keep=0; fi
    done
    if [[ "$keep" -eq 1 ]]; then printf '%s\n' "$l" >> "$tmp"; fi
  done < "$file"
  IFS=',' read -r -a more <<< "$add"
  for a in "${more[@]:-}"; do
    if [[ -n "$a" ]] && ! has_label "$tmp" "$a"; then printf '%s\n' "$a" >> "$tmp"; fi
  done
  mv "$tmp" "$file"
  exit 0
fi

if [[ "$cmd" == "issue" && "$sub" == "comment" ]]; then
  printf '%s#%s: %s\n' "$(flag --repo "$@")" "$3" "$(flag --body "$@")" >> "$STATE/comments.log"
  exit 0
fi

# Not a pull request: the hub falls back to `issue view`.
if [[ "$cmd" == "pr" && "$sub" == "view" ]]; then
  echo "fake-gh-hub: no pull request $3" >&2
  exit 1
fi

# `pr list`, `api` (comments) and anything else: nothing there.
echo '[]'
