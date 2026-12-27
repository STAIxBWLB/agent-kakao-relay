#!/usr/bin/env bash
# Credential-free checks used by pull requests and every release candidate.
set -euo pipefail
case "${1:-all}" in
  all|--policy|--code) ;;
  *) echo "Usage: scripts/check.sh [--policy|--code]" >&2; exit 2 ;;
esac
if [[ "${1:-}" != --code ]]; then
  python3 -I scripts/privacy_check.py --self-test
  bash tests/sign.sh
  bash tests/release.sh
fi
if [[ "${1:-}" != --policy ]]; then
  export CARGO_BUILD_JOBS=2
  node --test --test-concurrency=2 tests/*.test.cjs
  cargo fmt --all -- --check
  cargo clippy --locked --all-targets --all-features -- -D warnings
  bash tests/driver-isolation.sh
  swift test --package-path helpers/agent-kakao-driver --jobs 2
fi
