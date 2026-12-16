#!/usr/bin/env bash
# Stateful gh stub for hub tests and staging: issues with labels live in files,
# `issue list` filters by label and `issue edit` moves labels, so a hub and its
# workers can hand work over through it without touching GitHub.
#
# State: $ATR_FAKE_GH_STATE, else gh-state/ next to this script.
#   <state>/<owner>__<repo>/<N>.labels   one label per line
#   <state>/<owner>__<repo>/<N>.title    optional
#   <state>/<owner>__<repo>/<N>.state    optional: CLOSED or MERGED (absent = OPEN)
#   <state>/<owner>__<repo>/LABELS       optional: the labels the repo defines
#   <state>/<owner>__<repo>/<N>.head     optional: a pull request's head commit
#                                        (absent = a plain issue)
#   <state>/<owner>__<repo>/statuses/<sha>  commit statuses, one JSON per line
#   <state>/gh.log                       every invocation
#   <state>/comments.log                 `issue comment` bodies
#
# Helpers (not gh commands):
#   fake-gh-hub.sh seed <owner/repo> <N> <label[,label...]> [title] [closed|merged]
#                                  (with a state: created already closed or merged)
#   fake-gh-hub.sh close <owner/repo> <N> [merged]   close it, or merge it;
#                                                    like GitHub, labels stay
#   fake-gh-hub.sh reopen <owner/repo> <N>
#   fake-gh-hub.sh labels <owner/repo> <label[,label...]>   the repo's labels
#   fake-gh-hub.sh head <owner/repo> <N> <sha>      make it a pull request whose
#                                                    head is <sha> (or move it)
#   fake-gh-hub.sh pr-meta <owner/repo> <N> <key> <val>
#                                                    set PR watch metadata
#                                                    (branch, base, head_repo,
#                                                    mergeable, merge_state,
#                                                    checks, threads,
#                                                    updated_at, committed_at,
#                                                    reviewed_at, commented_at,
#                                                    draft)
#   fake-gh-hub.sh rate-limit on|off                 simulate GitHub rate limit
#   fake-gh-hub.sh show
#
# Like gh, `issue list` returns open issues only, and `issue view` reports
# `state` (OPEN, CLOSED or MERGED) for any number.
#
# `api repos/<owner>/<repo>/issues/<N>` answers like the REST API, which is
# what a worker asks before it starts a proof lane: `state` is `open` or
# `closed`, and a merged one is `closed` with `pull_request.merged_at` set.
# `api repos/<owner>/<repo>/pulls/<N>` answers for a merged one only; anything
# else here is an issue, not a pull request, so that is a 404 as on GitHub.
# `api -X POST repos/<owner>/<repo>/statuses/<sha> -f state=… -f context=…
# -f description=…` stores a commit status, and `api
# repos/<owner>/<repo>/commits/<sha>/statuses` lists them newest first, as
# GitHub does (#356). A pull request (`head` above) is listed by `pr list`
# with its `headRefOid` and answers `pr view` (by number with `--repo`, or by
# URL), whose `statusCheckRollup` is its `checks`; `issue list` leaves it out.
# Every other `api` path (comments, files) answers `[]`.
#
# `label list` answers the repo's LABELS file like `gh label list --json name`
# and fails when there is none (the hub then does not check labels, #369).
# With a LABELS file, `issue edit --add-label` of a label not in it fails like
# GitHub: `'<label>' not found`.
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

file_or() {
  if [[ -f "$1" ]]; then cat "$1"; else printf '%s' "$2"; fi
}

issue_json() {
  local dir="$1" n="$2" repo="${3:-}" title="issue $2" updated
  if [[ -f "$dir/$n.title" ]]; then title=$(cat "$dir/$n.title"); fi
  updated=$(file_or "$dir/$n.updated_at" "2026-01-01T00:00:00Z")
  printf '{"number":%s,"title":"%s","body":"dummy task","state":"%s","updatedAt":"%s","url":"https://github.com/%s/issues/%s","labels":%s}' \
    "$n" "$title" "$(state_of "$dir" "$n")" "$updated" "$repo" "$n" "$(labels_json "$dir/$n.labels")"
}

# When a merged one merged. The fixture keeps no clock.
MERGED_AT="2026-01-01T00:00:00Z"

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

if [[ "$cmd" == "labels" ]]; then
  dir=$(repo_dir "$2")
  mkdir -p "$dir"
  printf '%s\n' "$3" | tr ',' '\n' > "$dir/LABELS"
  exit 0
fi

if [[ "$cmd" == "label" && "$sub" == "list" ]]; then
  dir=$(repo_dir "$(flag --repo "$@")")
  if [[ ! -f "$dir/LABELS" ]]; then
    echo "fake-gh-hub: no labels seeded for $(flag --repo "$@")" >&2
    exit 1
  fi
  labels_json "$dir/LABELS"
  echo
  exit 0
fi

if [[ "$cmd" == "head" ]]; then
  dir=$(repo_dir "$2")
  if [[ ! -f "$dir/$3.labels" ]]; then
    echo "fake-gh-hub: no issue $3" >&2
    exit 1
  fi
  printf '%s' "$4" > "$dir/$3.head"
  exit 0
fi

if [[ "$cmd" == "pr-meta" ]]; then
  dir=$(repo_dir "$2")
  mkdir -p "$dir"
  printf '%s' "$5" > "$dir/$3.$4"
  exit 0
fi

if [[ "$cmd" == "rate-limit" ]]; then
  if [[ "${2:-}" == "on" ]]; then
    printf '%s' "${3:-http}" > "$STATE/RATE_LIMIT"
  else
    rm -f "$STATE/RATE_LIMIT"
  fi
  exit 0
fi

check_rate_limit() {
  if [[ -f "$STATE/RATE_LIMIT" ]]; then
    if [[ "$(cat "$STATE/RATE_LIMIT")" == "graphql" ]]; then
      printf '{"errors":[{"type":"RATE_LIMITED","message":"API rate limit already exceeded"}]}\n'
      exit 0
    fi
    echo "gh: API rate limit exceeded (HTTP 403)" >&2
    exit 1
  fi
}

pr_json() {
  local dir="$1" n="$2" repo="${3:-}" rollup="${4:-}" title="pr $2" branch base updated draft extra=
  if [[ -f "$dir/$n.title" ]]; then title=$(cat "$dir/$n.title"); fi
  branch=$(file_or "$dir/$n.branch" "pr-$n")
  base=$(file_or "$dir/$n.base" "main")
  updated=$(file_or "$dir/$n.updated_at" "2026-01-01T00:00:00Z")
  draft=$(file_or "$dir/$n.draft" "false")
  if [[ -n "$rollup" ]]; then extra=",\"statusCheckRollup\":$rollup"; fi
  printf '{"number":%s,"title":"%s","body":"dummy task","state":"%s","headRefOid":"%s","headRefName":"%s","baseRefName":"%s","updatedAt":"%s","isDraft":%s,"url":"https://github.com/%s/pull/%s","labels":%s%s}' \
    "$n" "$title" "$(state_of "$dir" "$n")" "$(cat "$dir/$n.head")" "$branch" "$base" "$updated" "$draft" "$repo" "$n" "$(labels_json "$dir/$n.labels")" "$extra"
}

if [[ "$cmd" == "pr" && ( "$sub" == "list" || "$sub" == "view" ) ]]; then
  check_rate_limit
  repo=$(flag --repo "$@")
  dir=$(repo_dir "$repo")
  if [[ "$sub" == "view" ]]; then
    n="$3"
    # `pr view https://github.com/<owner>/<repo>/pull/<N>` (watch's ready
    # check) names the repo in the URL.
    if [[ "$n" =~ ^https://github\.com/([^/]+/[^/]+)/pull/([0-9]+)$ ]]; then
      repo="${BASH_REMATCH[1]}"
      n="${BASH_REMATCH[2]}"
      dir=$(repo_dir "$repo")
    fi
    if [[ ! -f "$dir/$n.head" ]]; then
      echo "fake-gh-hub: no pull request $n" >&2
      exit 1
    fi
    # `statusCheckRollup` is the `checks` pr-meta (GraphQL check nodes).
    pr_json "$dir" "$n" "$repo" "$(file_or "$dir/$n.checks" "[]")"
    echo
    exit 0
  fi
  label=$(flag --label "$@")
  out=""
  for f in "$dir"/*.labels; do
    [[ -e "$f" ]] || continue
    n=$(basename "$f" .labels)
    [[ -f "$dir/$n.head" ]] || continue
    if [[ "$(state_of "$dir" "$n")" != "OPEN" ]]; then continue; fi
    if [[ -z "$label" ]] || has_label "$f" "$label"; then
      out="$out${out:+,}$(pr_json "$dir" "$n" "$repo")"
    fi
  done
  printf '[%s]\n' "$out"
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
  check_rate_limit
  repo=$(flag --repo "$@")
  dir=$(repo_dir "$repo")
  label=$(flag --label "$@")
  out=""
  for f in "$dir"/*.labels; do
    [[ -e "$f" ]] || continue
    n=$(basename "$f" .labels)
    # gh lists open issues unless asked otherwise; atr always asks for open.
    if [[ "$(state_of "$dir" "$n")" != "OPEN" ]]; then continue; fi
    # `gh issue list` does not return pull requests.
    if [[ -f "$dir/$n.head" ]]; then continue; fi
    if [[ -z "$label" ]] || has_label "$f" "$label"; then
      out="$out${out:+,}$(issue_json "$dir" "$n" "$repo")"
    fi
  done
  printf '[%s]\n' "$out"
  exit 0
fi

if [[ "$cmd" == "issue" && "$sub" == "view" ]]; then
  check_rate_limit
  repo=$(flag --repo "$@")
  dir=$(repo_dir "$repo")
  if [[ ! -f "$dir/$3.labels" ]]; then
    echo "fake-gh-hub: no issue $3" >&2
    exit 1
  fi
  issue_json "$dir" "$3" "$repo"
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
  if [[ -f "$dir/LABELS" && -n "$add" ]]; then
    IFS=',' read -r -a wanted <<< "$add"
    for a in "${wanted[@]}"; do
      if [[ -n "$a" ]] && ! has_label "$dir/LABELS" "$a"; then
        echo "failed to update https://github.com/$(flag --repo "$@")/issues/$3: '$a' not found" >&2
        exit 1
      fi
    done
  fi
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

# `gh api graphql` for per-PR watch (#511).
if [[ "$cmd" == "api" && "$sub" == "graphql" ]]; then
  check_rate_limit
  owner=""; name=""; number=""
  prev=""
  for a in "${@:3}"; do
    if [[ "$prev" == "-f" || "$prev" == "-F" || "$prev" == "--raw-field" || "$prev" == "--field" ]]; then
      case "$a" in
        owner=*) owner="${a#owner=}" ;;
        name=*) name="${a#name=}" ;;
        number=*) number="${a#number=}" ;;
      esac
    fi
    prev="$a"
  done
  repo="$owner/$name"
  dir=$(repo_dir "$repo")
  if [[ -z "$number" || ! -f "$dir/$number.head" ]]; then
    echo '{"data":{"repository":{"pullRequest":null}}}'
    exit 0
  fi
  title="pr $number"
  if [[ -f "$dir/$number.title" ]]; then title=$(cat "$dir/$number.title"); fi
  state=$(state_of "$dir" "$number")
  head=$(cat "$dir/$number.head")
  branch=$(file_or "$dir/$number.branch" "pr-$number")
  base=$(file_or "$dir/$number.base" "main")
  head_repo=$(file_or "$dir/$number.head_repo" "$repo")
  if [[ "$head_repo" == "null" || -z "$head_repo" ]]; then
    head_repo_json="null"
  else
    head_repo_json="{\"nameWithOwner\":\"$head_repo\"}"
  fi
  mergeable=$(file_or "$dir/$number.mergeable" "MERGEABLE")
  merge_state=$(file_or "$dir/$number.merge_state" "CLEAN")
  updated=$(file_or "$dir/$number.updated_at" "2026-01-01T00:00:00Z")
  committed=$(file_or "$dir/$number.committed_at" "$updated")
  draft=$(file_or "$dir/$number.draft" "false")
  checks=$(file_or "$dir/$number.checks" "[]")
  threads=$(file_or "$dir/$number.threads" "[]")
  reviews_json="[]"
  if [[ -f "$dir/$number.reviewed_at" ]]; then
    r_at=$(cat "$dir/$number.reviewed_at")
    reviews_json="[{\"submittedAt\":\"$r_at\",\"updatedAt\":\"$r_at\"}]"
  fi
  comments_json="[]"
  if [[ -f "$dir/$number.commented_at" ]]; then
    c_at=$(cat "$dir/$number.commented_at")
    comments_json="[{\"createdAt\":\"$c_at\",\"updatedAt\":\"$c_at\"}]"
  fi
  lbls="[]"
  if [[ -f "$dir/$number.labels" ]]; then lbls=$(labels_json "$dir/$number.labels"); fi
  printf '{"data":{"repository":{"pullRequest":{"number":%s,"title":"%s","url":"https://github.com/%s/pull/%s","state":"%s","isDraft":%s,"headRefName":"%s","baseRefName":"%s","headRefOid":"%s","headRepository":%s,"mergeable":"%s","mergeStateStatus":"%s","updatedAt":"%s","labels":{"nodes":%s},"commits":{"nodes":[{"commit":{"oid":"%s","committedDate":"%s","statusCheckRollup":{"contexts":{"nodes":%s}}}}]},"reviewThreads":{"nodes":%s},"reviews":{"nodes":%s},"comments":{"nodes":%s}}}}}\n' \
    "$number" "$title" "$repo" "$number" "$state" "$draft" "$branch" "$base" "$head" "$head_repo_json" "$mergeable" "$merge_state" "$updated" "$lbls" "$head" "$committed" "$checks" "$threads" "$reviews_json" "$comments_json"
  exit 0
fi

# `gh api repos/<owner>/<repo>/issues/<N>` and `.../pulls/<N>` (#256).
if [[ "$cmd" == "api" ]]; then
  path=""
  for a in "${@:2}"; do
    case "$a" in
      repos/*|/repos/*) path="${a#/}" ;;
    esac
  done
  if [[ "$path" =~ ^repos/([^/]+/[^/]+)/statuses/([0-9a-fA-F]+)$ ]]; then
    dir="$(repo_dir "${BASH_REMATCH[1]}")/statuses"
    sha="${BASH_REMATCH[2]}"
    mkdir -p "$dir"
    state=""; context=""; description=""
    prev=""
    for a in "${@:2}"; do
      if [[ "$prev" == "-f" || "$prev" == "--raw-field" ]]; then
        case "$a" in
          state=*) state="${a#state=}" ;;
          context=*) context="${a#context=}" ;;
          description=*) description="${a#description=}" ;;
        esac
      fi
      prev="$a"
    done
    # A plain JSON string: no quotes or backslashes in a test's description.
    line=$(printf '{"state":"%s","context":"%s","description":"%s"}' \
      "$state" "$context" "${description//\"/\'}")
    printf '%s\n' "$line" >> "$dir/$sha"
    printf '%s\n' "$line"
    exit 0
  fi
  if [[ "$path" =~ ^repos/([^/]+/[^/]+)/commits/([0-9a-fA-F]+)/statuses$ ]]; then
    file="$(repo_dir "${BASH_REMATCH[1]}")/statuses/${BASH_REMATCH[2]}"
    if [[ ! -f "$file" ]]; then
      echo '[]'
      exit 0
    fi
    # Newest first, like GitHub.
    printf '[%s]\n' "$(awk '{ l[NR] = $0 } END { for (i = NR; i > 0; i--) print l[i] }' "$file" | paste -sd, -)"
    exit 0
  fi
  if [[ "$path" =~ ^repos/([^/]+/[^/]+)/(pulls|issues)(\?(.*))?$ ]]; then
    check_rate_limit
    repo="${BASH_REMATCH[1]}"
    what="${BASH_REMATCH[2]}"
    qs="${BASH_REMATCH[4]:-}"
    dir=$(repo_dir "$repo")
    per_page=100
    page=1
    IFS='&' read -r -a pairs <<< "$qs"
    for kv in "${pairs[@]:-}"; do
      case "$kv" in
        per_page=*) per_page="${kv#per_page=}" ;;
        page=*) page="${kv#page=}" ;;
      esac
    done
    start=$(( (page - 1) * per_page ))
    end=$(( start + per_page ))
    idx=0
    out=""
    # Numeric sort so pagination is deterministic.
    nums=()
    for f in "$dir"/*.labels; do
      [[ -e "$f" ]] || continue
      nums+=("$(basename "$f" .labels)")
    done
    if [[ "${#nums[@]}" -gt 0 ]]; then
      while IFS= read -r n; do
        [[ -z "$n" ]] && continue
        if [[ "$(state_of "$dir" "$n")" != "OPEN" ]]; then continue; fi
        if [[ "$what" == "pulls" ]]; then
          [[ -f "$dir/$n.head" ]] || continue
        fi
        if [[ "$idx" -ge "$start" && "$idx" -lt "$end" ]]; then
          title="$what $n"
          if [[ -f "$dir/$n.title" ]]; then title=$(cat "$dir/$n.title"); fi
          updated=$(file_or "$dir/$n.updated_at" "2026-01-01T00:00:00Z")
          lbls=$(labels_json "$dir/$n.labels")
          if [[ "$what" == "pulls" ]]; then
            branch=$(file_or "$dir/$n.branch" "pr-$n")
            base=$(file_or "$dir/$n.base" "main")
            head=$(cat "$dir/$n.head")
            head_repo=$(file_or "$dir/$n.head_repo" "$repo")
            if [[ "$head_repo" == "null" || -z "$head_repo" ]]; then
              rest_head_repo="null"
            else
              rest_head_repo="{\"full_name\":\"$head_repo\"}"
            fi
            draft=$(file_or "$dir/$n.draft" "false")
            item=$(printf '{"number":%s,"title":"%s","html_url":"https://github.com/%s/pull/%s","draft":%s,"updated_at":"%s","head":{"ref":"%s","sha":"%s","repo":%s},"base":{"ref":"%s"},"labels":%s}' \
              "$n" "$title" "$repo" "$n" "$draft" "$updated" "$branch" "$head" "$rest_head_repo" "$base" "$lbls")
          else
            pr_field=""
            if [[ -f "$dir/$n.head" ]]; then pr_field=',"pull_request":{}'; fi
            item=$(printf '{"number":%s,"title":"%s","html_url":"https://github.com/%s/issues/%s","updated_at":"%s","labels":%s%s}' \
              "$n" "$title" "$repo" "$n" "$updated" "$lbls" "$pr_field")
          fi
          out="$out${out:+,}$item"
        fi
        idx=$(( idx + 1 ))
      done < <(printf '%s\n' "${nums[@]}" | sort -n)
    fi
    printf '[%s]\n' "$out"
    exit 0
  fi
  if [[ "$path" =~ ^repos/([^/]+/[^/]+)/(issues|pulls)/([0-9]+)$ ]]; then
    dir=$(repo_dir "${BASH_REMATCH[1]}")
    what="${BASH_REMATCH[2]}"
    n="${BASH_REMATCH[3]}"
    if [[ ! -f "$dir/$n.labels" ]]; then
      echo "gh: Not Found (HTTP 404)" >&2
      exit 1
    fi
    state=$(state_of "$dir" "$n")
    title="issue $n"
    if [[ -f "$dir/$n.title" ]]; then title=$(cat "$dir/$n.title"); fi
    if [[ "$what" == "pulls" ]]; then
      if [[ "$state" != "MERGED" ]]; then
        echo "gh: Not Found (HTTP 404)" >&2
        exit 1
      fi
      printf '{"number":%s,"title":"%s","state":"closed","merged":true,"merged_at":"%s"}\n' \
        "$n" "$title" "$MERGED_AT"
      exit 0
    fi
    case "$state" in
      OPEN) rest='"state":"open"' ;;
      MERGED) rest="\"state\":\"closed\",\"pull_request\":{\"merged_at\":\"$MERGED_AT\"}" ;;
      *) rest='"state":"closed"' ;;
    esac
    printf '{"number":%s,"title":"%s",%s,"labels":%s}\n' \
      "$n" "$title" "$rest" "$(labels_json "$dir/$n.labels")"
    exit 0
  fi
fi

# Any other `api` path (comments, files) and anything else: nothing there.
echo '[]'
