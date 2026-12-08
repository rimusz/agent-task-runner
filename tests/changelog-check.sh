#!/bin/sh
# Checks contrib/changelog-check.sh (structure mode and --release mode)
# and validates the repository's own CHANGELOG.md.
# Run: sh tests/changelog-check.sh
set -eu

repo=$(CDPATH='' cd -- "$(dirname "$0")/.." && pwd)
script="$repo/contrib/changelog-check.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fails=0

expect_ok() {
    name=$1
    shift
    if out=$(sh "$script" "$@" 2>&1); then
        echo "ok   $name"
    else
        echo "FAIL $name (expected pass, got failure):"
        printf '%s\n' "$out"
        fails=$((fails + 1))
    fi
}

expect_fail() {
    name=$1
    needle=$2
    shift 2
    if out=$(sh "$script" "$@" 2>&1); then
        echo "FAIL $name (expected failure containing '$needle', got pass):"
        printf '%s\n' "$out"
        fails=$((fails + 1))
    elif printf '%s\n' "$out" | grep -qF "$needle"; then
        echo "ok   $name"
    else
        echo "FAIL $name (expected stderr containing '$needle'):"
        printf '%s\n' "$out"
        fails=$((fails + 1))
    fi
}

# 1. Real repository CHANGELOG.md must pass structure check.
expect_ok repo-changelog "$repo/CHANGELOG.md"

# 2. Valid changelog with unreleased entries (structure mode ok, release mode fails).
cat > "$tmp/populated.md" <<'EOF'
# Changelog

## Unreleased

### Added

- Upcoming feature.

## v0.1.79 (2026-12-07)

### Added

- Shipped feature.

## v0.1.78 (2024-02-29)

### Fixed

- Leap-year release with fenced example:

  ```markdown
  # not a real title
  ## not a real release
  ~~~
  ```
EOF
expect_ok populated-structure "$tmp/populated.md"
expect_fail populated-release-wrong-top "must be the top release section" --release v0.1.80 "$tmp/populated.md"
expect_fail populated-release-unreleased-not-empty "must be empty when releasing v0.1.79" --release v0.1.79 "$tmp/populated.md"

# 3. Valid cut changelog (empty Unreleased + HTML comment allowed).
cat > "$tmp/cut.md" <<'EOF'
# Changelog

## Unreleased

<!-- Add unreleased changes here -->

## v0.1.80 (2026-12-08)

### Added

- Ready to ship.

## v0.1.79 (2026-12-07)

### Fixed

- Previous fix.
EOF
expect_ok cut-structure "$tmp/cut.md"
expect_ok cut-release-v --release v0.1.80 "$tmp/cut.md"
expect_ok cut-release-bare --release 0.1.80 "$tmp/cut.md"
expect_ok cut-release-eq --release=v0.1.80 "$tmp/cut.md"
expect_ok cut-release-ref --release refs/tags/v0.1.80 "$tmp/cut.md"
expect_fail cut-release-mismatch "found v0.1.80" --release v0.1.81 "$tmp/cut.md"

# 4. Leftover subsection heading under Unreleased blocks release mode.
cat > "$tmp/leftover-sub.md" <<'EOF'
# Changelog

## Unreleased

### Added

## v0.1.80 (2026-12-08)

### Added

- Ready to ship.
EOF
expect_ok leftover-sub-structure "$tmp/leftover-sub.md"
expect_fail leftover-sub-release "must be empty when releasing v0.1.80" --release v0.1.80 "$tmp/leftover-sub.md"

# 5. Missing title.
cat > "$tmp/no-title.md" <<'EOF'
## Unreleased

## v0.1.1 (2026-12-01)

- First release.
EOF
expect_fail missing-title "expected '# Changelog'" "$tmp/no-title.md"

# 6. Missing Unreleased.
cat > "$tmp/no-unreleased.md" <<'EOF'
# Changelog

## v0.1.1 (2026-12-01)

- First release.
EOF
expect_fail missing-unreleased "'## Unreleased' must appear before" "$tmp/no-unreleased.md"

# 7. Duplicate Unreleased.
cat > "$tmp/dup-unreleased.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-12-01)

- First release.

## Unreleased
EOF
expect_fail dup-unreleased "duplicate '## Unreleased'" "$tmp/dup-unreleased.md"

# 8. Stray H1 heading.
cat > "$tmp/stray-h1.md" <<'EOF'
# Changelog

## Unreleased

# v0.1.1 (2026-12-01)

- First release.
EOF
expect_fail stray-h1 "unexpected top-level heading" "$tmp/stray-h1.md"

# 9. Malformed heading (missing space).
cat > "$tmp/malformed.md" <<'EOF'
# Changelog

## Unreleased

##v0.1.1 (2026-12-01)

- First release.
EOF
expect_fail malformed-h2 "missing space after '##'" "$tmp/malformed.md"

# 10. Invalid release heading format.
cat > "$tmp/bad-heading.md" <<'EOF'
# Changelog

## Unreleased

## 0.1.1 (2026-12-01)

- Missing v prefix.
EOF
expect_fail bad-heading "invalid release heading" "$tmp/bad-heading.md"

# 11. Invalid calendar dates (non-leap Feb 29, month 13).
cat > "$tmp/bad-leap.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-02-29)

- Not a leap year.
EOF
expect_fail bad-leap-date "invalid release date '2026-02-29'" "$tmp/bad-leap.md"

cat > "$tmp/bad-month.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-13-01)

- Invalid month.
EOF
expect_fail bad-month "invalid release date '2026-13-01'" "$tmp/bad-month.md"

# 12. Duplicate version and wrong order.
cat > "$tmp/dup-ver.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.2 (2026-12-02)

- Second.

## v0.1.2 (2026-12-01)

- Duplicate.
EOF
expect_fail dup-ver "duplicate release version v0.1.2" "$tmp/dup-ver.md"

cat > "$tmp/wrong-order.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-12-01)

- Older first.

## v0.1.2 (2026-12-02)

- Newer second.
EOF
expect_fail wrong-order "releases must be in descending order" "$tmp/wrong-order.md"

# 13. Empty release section.
cat > "$tmp/empty-release.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.2 (2026-12-02)

### Fixed

## v0.1.1 (2026-12-01)

- First.
EOF
expect_fail empty-release "has no bullet entries" "$tmp/empty-release.md"

# 14. Duplicate subsection heading.
cat > "$tmp/dup-sub.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-12-01)

### Fixed

- One.

### Fixed

- Two.
EOF
expect_fail dup-sub "duplicate subsection '### Fixed'" "$tmp/dup-sub.md"

# 15. Unclosed fenced code block.
cat > "$tmp/unclosed-fence.md" <<'EOF'
# Changelog

## Unreleased

## v0.1.1 (2026-12-01)

- Example:

  ```toml
  enabled = true
EOF
expect_fail unclosed-fence "unclosed fenced code block" "$tmp/unclosed-fence.md"

# 16. CLI argument errors.
expect_fail invalid-release-arg "invalid release version" --release vfoo "$tmp/cut.md"
expect_fail missing-file "file not found" "$tmp/does-not-exist.md"

if [ "$fails" -ne 0 ]; then
    echo "$fails changelog-check case(s) failed"
    exit 1
fi
echo "all changelog-check cases passed"
