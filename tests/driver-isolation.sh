#!/usr/bin/env bash
# Run the suite with recording drivers in both ambient search locations.
# Pass optional test filters after the script name.
set -euo pipefail

sandbox=$(mktemp -d)
trap 'rm -rf "$sandbox"' EXIT
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
# A separate target also keeps binaries beside existing build outputs out.
export HOME="$sandbox/home" CARGO_TARGET_DIR="$sandbox/target"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export PATH="$sandbox/bin:$PATH" AGENT_KAKAO_RELAY_NO_LAUNCHD=1
unset AGENT_KAKAO_RELAY_NO_UI MARU_KAKAO_RELAY_NO_UI

drivers=("$HOME/.agent-kakao-relay/bin" "$sandbox/bin")
for dir in "${drivers[@]}"; do
    mkdir -p "$dir"
    cat > "$dir/agent-kakao-driver" <<'DRIVER'
#!/bin/sh
echo called >> "$0.calls"
exit 1
DRIVER
    chmod 700 "$dir/agent-kakao-driver"
done

status=0
cargo test --locked --all-targets --no-fail-fast -- --test-threads=1 "$@" || status=$?
for dir in "${drivers[@]}"; do
    if [[ -s "$dir/agent-kakao-driver.calls" ]]; then
        echo "Unexpected ambient driver calls: $(wc -l < "$dir/agent-kakao-driver.calls")" >&2
        exit 1
    fi
done
echo "Ambient driver calls: 0"
exit "$status"
