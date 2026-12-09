#!/bin/sh
# Validate CHANGELOG.md structure and release cuts.
#
# Usage:
#   sh contrib/changelog-check.sh [CHANGELOG.md]
#   sh contrib/changelog-check.sh --release <vX.Y.Z|X.Y.Z> [CHANGELOG.md]
#
# Structure mode (default, CI):
#   - Starts with '# Changelog' and '## Unreleased' as the first section.
#   - Every other '##' heading is '## vX.Y.Z (YYYY-MM-DD)' with a valid date,
#     unique semver, strictly descending version order, and at least one bullet.
#   - No duplicate '###' headings within a section.
#
# Release mode (--release vX.Y.Z, pre-release and release.yml):
#   - All structure checks above.
#   - The top versioned section directly under '## Unreleased' is '## vX.Y.Z (...)'.
#   - '## Unreleased' has no entries left in it (ready for the next cycle).
set -euf

usage() {
    cat <<'EOF'
Usage: sh contrib/changelog-check.sh [--release <vX.Y.Z|X.Y.Z>] [CHANGELOG.md]
EOF
}

release_ver=""
file=""

while [ $# -gt 0 ]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --release)
            if [ $# -lt 2 ]; then
                echo "changelog-check: --release requires a version (e.g. v0.1.80)" >&2
                exit 1
            fi
            release_ver=$2
            shift 2
            ;;
        --release=*)
            release_ver=${1#--release=}
            shift
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "changelog-check: unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
        *)
            if [ -n "$file" ]; then
                echo "changelog-check: unexpected extra argument: $1" >&2
                usage >&2
                exit 1
            fi
            file=$1
            shift
            ;;
    esac
done

if [ $# -gt 0 ]; then
    if [ -n "$file" ] || [ $# -gt 1 ]; then
        echo "changelog-check: unexpected extra argument: $1" >&2
        usage >&2
        exit 1
    fi
    file=$1
fi

if [ -z "$file" ]; then
    file="CHANGELOG.md"
fi

if [ -n "$release_ver" ]; then
    release_ver=${release_ver#refs/tags/}
    release_ver=${release_ver#v}
    if ! printf '%s\n' "$release_ver" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+$'; then
        echo "changelog-check: invalid release version: ${release_ver} (want vX.Y.Z or X.Y.Z)" >&2
        exit 1
    fi
fi

if [ ! -f "$file" ]; then
    echo "changelog-check: file not found: $file" >&2
    exit 1
fi

awk -v release_ver="$release_ver" -v file="$file" '
function fail(msg) {
    printf "%s: %s\n", file, msg > "/dev/stderr"
    errors++
}

function valid_date(d,    parts, y, m, day, maxd) {
    if (d !~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/) {
        return 0
    }
    split(d, parts, "-")
    y = parts[1] + 0
    m = parts[2] + 0
    day = parts[3] + 0
    if (m < 1 || m > 12 || day < 1) {
        return 0
    }
    maxd = 31
    if (m == 4 || m == 6 || m == 9 || m == 11) {
        maxd = 30
    } else if (m == 2) {
        if ((y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)) {
            maxd = 29
        } else {
            maxd = 28
        }
    }
    return day <= maxd
}

function finish_section() {
    if (cur_sec != "" && cur_sec != "Unreleased" && sec_bullets == 0) {
        fail("release section '\''" cur_sec "'\'' has no bullet entries")
    }
}

BEGIN {
    errors = 0
    saw_title = 0
    saw_unreleased = 0
    in_fence = 0
    fence_char = ""
    fence_len = 0
    in_comment = 0
    cur_sec = ""
    sec_bullets = 0
    unreleased_content_line = 0
    first_release = ""
    has_prev = 0
    prev_maj = 0
    prev_min = 0
    prev_pat = 0
    prev_ver = ""
}

{
    sub(/\r$/, "")
    trimmed = $0
    sub(/^[ \t]+/, "", trimmed)

    if (!in_fence) {
        if (trimmed ~ /^```/ || trimmed ~ /^~~~/) {
            if (cur_sec == "Unreleased" && unreleased_content_line == 0) {
                unreleased_content_line = NR
            }
            in_fence = 1
            fence_char = substr(trimmed, 1, 1)
            if (fence_char == "`") {
                match(trimmed, /^`+/)
            } else {
                match(trimmed, /^~+/)
            }
            fence_len = RLENGTH
            next
        }
    } else {
        if ((fence_char == "`" && trimmed ~ /^```+[ \t]*$/) || (fence_char == "~" && trimmed ~ /^~~~+[ \t]*$/)) {
            if (fence_char == "`") {
                match(trimmed, /^`+/)
            } else {
                match(trimmed, /^~+/)
            }
            if (RLENGTH >= fence_len) {
                in_fence = 0
                fence_char = ""
                fence_len = 0
            }
        }
        next
    }

    if (!saw_title) {
        if (trimmed == "") {
            next
        }
        if ($0 != "# Changelog") {
            fail("line " NR ": expected '\''# Changelog'\'' as the first heading, found '\''" $0 "'\''")
        }
        saw_title = 1
        next
    }

    if ($0 ~ /^#($|[^#])/) {
        fail("line " NR ": unexpected top-level heading '\''" $0 "'\'' (only '\''# Changelog'\'' is allowed)")
        next
    }

    if ($0 ~ /^##($|[^# ])/) {
        fail("line " NR ": malformed '\''##'\'' heading '\''" $0 "'\'' (missing space after '\''##'\'')")
        next
    }

    if ($0 ~ /^## /) {
        finish_section()
        in_comment = 0
        split("", subheadings)
        sec_bullets = 0

        heading = substr($0, 4)
        if (heading == "Unreleased") {
            if (saw_unreleased) {
                fail("line " NR ": duplicate '\''## Unreleased'\'' section")
            } else if (cur_sec != "") {
                fail("line " NR ": '\''## Unreleased'\'' must be the first section")
            }
            saw_unreleased = 1
            cur_sec = "Unreleased"
            next
        }

        if (!saw_unreleased) {
            fail("line " NR ": '\''## Unreleased'\'' must appear before '\''" $0 "'\''")
        }

        if (heading !~ /^v[0-9]+\.[0-9]+\.[0-9]+ \([0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]\)$/) {
            fail("line " NR ": invalid release heading '\''" $0 "'\'' (want '\''## vX.Y.Z (YYYY-MM-DD)'\'')")
            cur_sec = heading
            next
        }

        split(heading, hparts, " ")
        vtag = hparts[1]
        ver = substr(vtag, 2)
        dt = hparts[2]
        dt = substr(dt, 2, length(dt) - 2)

        if (!valid_date(dt)) {
            fail("line " NR ": invalid release date '\''" dt "'\'' in '\''" $0 "'\''")
        }

        if (ver in seen_ver) {
            fail("line " NR ": duplicate release version v" ver)
        } else {
            seen_ver[ver] = NR
        }

        split(ver, vp, ".")
        maj = vp[1] + 0
        min = vp[2] + 0
        pat = vp[3] + 0

        if (has_prev) {
            if (maj > prev_maj || (maj == prev_maj && (min > prev_min || (min == prev_min && pat >= prev_pat)))) {
                fail("line " NR ": releases must be in descending order (v" ver " follows v" prev_ver ")")
            }
        }
        has_prev = 1
        prev_maj = maj
        prev_min = min
        prev_pat = pat
        prev_ver = ver

        if (first_release == "") {
            first_release = ver
        }
        cur_sec = vtag
        next
    }

    if ($0 ~ /^###($|[^# ])/) {
        fail("line " NR ": malformed '\''###'\'' heading '\''" $0 "'\'' (missing space after '\''###'\'')")
        next
    }

    if ($0 ~ /^### /) {
        sub_title = substr($0, 5)
        sub(/^[ \t]+/, "", sub_title)
        sub(/[ \t]+$/, "", sub_title)
        if (cur_sec == "") {
            fail("line " NR ": subsection '\''" $0 "'\'' appears before any '\''##'\'' section")
        } else if (sub_title == "") {
            fail("line " NR ": empty '\''###'\'' heading")
        } else if (sub_title in subheadings) {
            fail("line " NR ": duplicate subsection '\''### " sub_title "'\'' in " cur_sec)
        } else {
            subheadings[sub_title] = NR
        }
        if (cur_sec == "Unreleased" && unreleased_content_line == 0) {
            unreleased_content_line = NR
        }
        next
    }

    if (cur_sec == "Unreleased") {
        if (in_comment) {
            if (index(trimmed, "-->") > 0) {
                after = substr(trimmed, index(trimmed, "-->") + 3)
                sub(/^[ \t]+/, "", after)
                in_comment = 0
                if (after != "" && unreleased_content_line == 0) {
                    unreleased_content_line = NR
                }
            }
            next
        }
        if (trimmed == "") {
            next
        }
        if (trimmed ~ /^<!--/) {
            if (index(trimmed, "-->") == 0) {
                in_comment = 1
            } else {
                after = substr(trimmed, index(trimmed, "-->") + 3)
                sub(/^[ \t]+/, "", after)
                if (after != "" && unreleased_content_line == 0) {
                    unreleased_content_line = NR
                }
            }
            next
        }
        if (unreleased_content_line == 0) {
            unreleased_content_line = NR
        }
        next
    }

    if (cur_sec != "" && ($0 ~ /^- / || $0 ~ /^\* /)) {
        sec_bullets++
    }
}

END {
    if (!saw_title) {
        fail("missing '\''# Changelog'\'' heading")
    }
    if (!saw_unreleased) {
        fail("missing '\''## Unreleased'\'' section")
    }
    if (in_fence) {
        fail("unclosed fenced code block")
    }
    finish_section()

    if (release_ver != "") {
        if (first_release != release_ver) {
            if (first_release == "") {
                found = "none"
            } else {
                found = "v" first_release
            }
            fail("release v" release_ver " must be the top release section under '\''## Unreleased'\'' (found " found "); rename '\''## Unreleased'\'' to '\''## v" release_ver " (YYYY-MM-DD)'\'' and add a fresh '\''## Unreleased'\'' heading above it")
        }
        if (unreleased_content_line > 0) {
            fail("line " unreleased_content_line ": '\''## Unreleased'\'' must be empty when releasing v" release_ver " (move entries into '\''## v" release_ver " (YYYY-MM-DD)'\'' first)")
        }
    }

    if (errors > 0) {
        exit 1
    }
}
' "$file"

if [ -n "$release_ver" ]; then
    echo "changelog ok (v${release_ver} in ${file})"
else
    echo "changelog ok (${file})"
fi
