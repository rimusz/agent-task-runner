#!/usr/bin/env bash
# Read-only gh stub. Logs every invocation; write verbs fail.
set -euo pipefail

# State lives in the `fake/` folder beside the harness `bin/`, or in
# $ATR_FAKE_DIR. No shared default: see fake-agent.sh (#229).
SELF_DIR=$(cd "$(dirname "$0")" && pwd)
if [[ -d "$SELF_DIR/../fake" ]]; then
  DIR=$(cd "$SELF_DIR/../fake" && pwd)
elif [[ -n "${ATR_FAKE_DIR:-}" ]]; then
  DIR="$ATR_FAKE_DIR"
  mkdir -p "$DIR"
else
  echo "fake-gh.sh: no $SELF_DIR/../fake and no ATR_FAKE_DIR; copy this script into <test temp dir>/bin and create <test temp dir>/fake" >&2
  exit 97
fi
printf '%s\n' "$*" >> "$DIR/gh-invocations.log"

write=0
prev=""
for a in "$@"; do
  ua=$(printf '%s' "$a" | tr '[:lower:]' '[:upper:]')
  if [[ "$prev" == "-X" || "$prev" == "--method" ]]; then
    case "$ua" in POST|PUT|PATCH|DELETE) write=1 ;; esac
  fi
  prev="$a"
done
cmd="${1:-}"
sub="${2:-}"
case "$cmd $sub" in
  "issue comment"|"issue edit"|"issue create"|"issue delete"|"issue close"|"issue reopen"|"issue develop"|"issue transfer"|"issue pin"|"issue unpin"|"pr create"|"pr comment"|"pr edit"|"pr merge"|"pr close"|"pr ready"|"pr review"|"label create"|"label delete"|"label edit"|"label clone")
    write=1 ;;
esac
if [[ "$cmd $sub" == "pr create" && -f "$DIR/gh-allow-pr" ]]; then
  printf '%s\n' "$@" >> "$DIR/gh-pr.log"
  # atr sends the PR description on stdin (`--body-file -`).
  case " $* " in *" --body-file - "*) cat >> "$DIR/gh-pr.log" ;; esac
  echo "https://github.com/example/repo/pull/7"
  exit 0
fi
if [[ "$cmd $sub" == "issue comment" && -f "$DIR/gh-allow-comment" ]]; then
  printf '%s\n' "$@" >> "$DIR/gh-comment.log"
  case " $* " in *" --body-file - "*) cat >> "$DIR/gh-comment.log" ;; esac
  printf '\n---END-COMMENT---\n' >> "$DIR/gh-comment.log"
  echo "https://github.com/example/repo/issues/1#issuecomment-1"
  exit 0
fi
if [[ "$write" -eq 1 ]]; then
  echo "$*" >> "$DIR/gh-writes.log"
  echo "fake-gh: refusing write: $*" >&2
  exit 2
fi

if [[ "$cmd" == "issue" && "$sub" == "list" ]]; then
  # Optional per-label answers: gh-issues-by-label/<label>.json, or <label>.fail.
  if [[ -d "$DIR/gh-issues-by-label" ]]; then
    label=""
    prev=""
    for a in "$@"; do
      if [[ "$prev" == "--label" ]]; then label="$a"; fi
      prev="$a"
    done
    if [[ -f "$DIR/gh-issues-by-label/$label.fail" ]]; then
      echo "fake-gh: issue list failed for $label" >&2
      exit 1
    fi
    if [[ -f "$DIR/gh-issues-by-label/$label.json" ]]; then
      cat "$DIR/gh-issues-by-label/$label.json"
    else
      echo '[]'
    fi
    exit 0
  fi
  if [[ -f "$DIR/gh-issues.json" ]]; then
    cat "$DIR/gh-issues.json"
  else
    echo '[]'
  fi
  exit 0
fi
if [[ "$cmd" == "pr" && "$sub" == "list" ]]; then
  # Optional answer for `gh pr list` (open pull requests of a branch).
  if [[ -f "$DIR/gh-pr-list.json" ]]; then
    cat "$DIR/gh-pr-list.json"
  else
    echo '[]'
  fi
  exit 0
fi
if [[ "$cmd" == "api" ]]; then
  if [[ "$sub" == repos/*/pulls/* && -f "$DIR/gh-pr-meta.json" ]]; then
    cat "$DIR/gh-pr-meta.json"
  elif [[ -f "$DIR/gh-comments.json" ]]; then
    cat "$DIR/gh-comments.json"
  else
    echo '[]'
  fi
  exit 0
fi
if [[ "$cmd" == "repo" && "$sub" == "clone" ]]; then
  dest="${4:-}"
  src_repo="${3:-}"
  if [[ -z "$dest" ]]; then
    dest=$(basename "${src_repo}")
  fi
  mkdir -p "$(dirname "$dest")"
  clone_src="${ATR_SHADOW_CLONE_SRC:-}"
  if [[ -z "$clone_src" && -f "$DIR/clone-src" ]]; then
    clone_src=$(cat "$DIR/clone-src")
  fi
  if [[ -n "$clone_src" && -d "$clone_src" ]]; then
    git clone -- "$clone_src" "$dest"
  else
    git init -b main "$dest"
    git -C "$dest" config user.email "atr@example.test"
    git -C "$dest" config user.name "atr"
    git -C "$dest" config commit.gpgsign false
    echo "shadow clone" > "$dest/README.md"
    git -C "$dest" add README.md
    git -C "$dest" commit -m init
  fi
  exit 0
fi
echo '[]'
exit 0
