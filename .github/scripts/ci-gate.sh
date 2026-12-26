#!/usr/bin/env bash
# Decides whether a pull request changed only documents, and whether the CI jobs ended as
# planned. ci.yml calls it; `ci-gate.sh self-test` checks both rules.
#
#   ci-gate.sh docs-only   changed paths on stdin, one per line; a rename gives both paths
#   ci-gate.sh aggregate <event> <docs_only> <decision result> <macos result>
set -euo pipefail

# Documents are root *.md and docs/**. A change to them alone skips the macOS job.
# tests/dashboard.test.cjs reads README.md, so a README-only change is first tested by the
# next full run. Documents elsewhere, such as fixture text, count as source.
is_doc() {
  case "$1" in
    docs/*) return 0 ;;
    */*) return 1 ;;
    *.md) return 0 ;;
    *) return 1 ;;
  esac
}

# Prints true only when every changed path is a document. An empty list means false: full run.
docs_only() {
  local seen=false name
  while IFS= read -r name; do
    [ -n "$name" ] || continue
    if ! is_doc "$name"; then echo false; return 0; fi
    seen=true
  done
  echo "$seen"
}

aggregate() {
  local event="$1" docs="$2" decision="$3" macos="$4" want=success
  if [ "$decision" != success ]; then
    echo "ci-ok: the decision job ended as '$decision', so nothing is verified; re-run the workflow" >&2
    return 1
  fi
  if [ "$event" = pull_request ] && [ "$docs" = true ]; then want=skipped; fi
  if [ "$macos" != "$want" ]; then
    echo "ci-ok: macos-arm64 ended as '$macos', expected '$want'; read that job's log, or re-run it if it was cancelled" >&2
    return 1
  fi
  echo "ci-ok: macos-arm64 ended as planned ($want)"
}

self_test() {
  local failed=0
  check() { # <expected> <label> <actual>
    if [ "$1" != "$3" ]; then echo "FAIL $2: expected $1, got $3" >&2; failed=1; fi
  }
  docs() { printf '%b' "$1" | docs_only; }
  check true  "root and docs files"        "$(docs 'README.md\ndocs/a/b.md\n')"
  check true  "docs image"                 "$(docs 'docs/a.png\n')"
  check false "source file"                "$(docs 'README.md\nsrc/main.rs\n')"
  check false "document outside docs/"     "$(docs 'deploy/notes.md\n')"
  check false "workflow file"              "$(docs '.github/workflows/ci.yml\n')"
  check false "this script"                "$(docs '.github/scripts/ci-gate.sh\n')"
  check false "source renamed to document" "$(docs 'docs/a.md\nsrc/a.rs\n')"
  check true  "document renamed"           "$(docs 'docs/b.md\ndocs/a.md\n')"
  check false "empty list"                 "$(docs '')"
  gate() { if aggregate "$@" >/dev/null 2>&1; then echo pass; else echo fail; fi; }
  check pass "PR, full run"           "$(gate pull_request false success success)"
  check pass "PR, documents only"     "$(gate pull_request true success skipped)"
  check pass "main push"              "$(gate push '' success success)"
  check fail "PR, failed job"         "$(gate pull_request false success failure)"
  check fail "PR, cancelled job"      "$(gate pull_request false success cancelled)"
  check fail "PR, unplanned skip"     "$(gate pull_request false success skipped)"
  check fail "PR, no classification"  "$(gate pull_request '' success skipped)"
  check fail "PR, unplanned run"      "$(gate pull_request true success success)"
  check fail "push, unplanned skip"   "$(gate push true success skipped)"
  check fail "decision failed"        "$(gate pull_request false failure skipped)"
  [ "$failed" = 0 ] && echo "ci-gate self-test passed"
  return "$failed"
}

case "${1:-}" in
  docs-only) docs_only ;;
  aggregate) aggregate "$2" "$3" "$4" "$5" ;;
  self-test) self_test ;;
  *) echo "usage: ci-gate.sh docs-only | aggregate <event> <docs_only> <decision> <macos> | self-test" >&2; exit 2 ;;
esac
