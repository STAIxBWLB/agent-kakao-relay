#!/usr/bin/env bash
# Build the native accessibility driver: a Swift package (the AX shell plus
# the DriverCore library that `swift test` covers), no dependencies.
#
#   helpers/agent-kakao-driver/build.sh [--no-install]
#
# Produces target/agent-kakao-driver and, when the relay is installed, a copy
# next to the relay binary in ~/.agent-kakao-relay/bin so `files.helper: auto`
# finds it. deploy/setup.sh builds through this script with
# --no-install and signs the installed copy with the .driver identifier.
#
# --no-install (or AGENT_KAKAO_DRIVER_NO_INSTALL=1) skips that copy. The
# MARU_KAKAO_DRIVER_NO_INSTALL compatibility alias is also supported. An unsigned
# build dropped over the installed helper loses its Accessibility grant and
# breaks the next collection pass, so use it whenever you are only testing a
# build.
set -euo pipefail

NO_INSTALL="${AGENT_KAKAO_DRIVER_NO_INSTALL:-${MARU_KAKAO_DRIVER_NO_INSTALL:-0}}"
[[ "${1:-}" == "--no-install" ]] && NO_INSTALL=1

HELPER_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="$HELPER_DIR/target/agent-kakao-driver"
INSTALL_BIN="$HOME/.agent-kakao-relay/bin"
SERVICE_ID_FILE="$HELPER_DIR/../../service-id"
[[ -f "$SERVICE_ID_FILE" ]] || SERVICE_ID_FILE="$HELPER_DIR/../../deploy/service-id"

command -v swift >/dev/null 2>&1 || {
  echo "swift not found — install Xcode command line tools: xcode-select --install" >&2
  exit 1
}

swift build --jobs 2 -c release --package-path "$HELPER_DIR" --product agent-kakao-driver
BIN_PATH="$(swift build --jobs 2 -c release --package-path "$HELPER_DIR" --show-bin-path)"
mkdir -p "$HELPER_DIR/target"
cp "$BIN_PATH/agent-kakao-driver" "$OUT"
echo "built $OUT"

if [[ "$NO_INSTALL" == "1" ]]; then
  echo "not installing (--no-install); run it from $OUT"
elif [[ -d "$INSTALL_BIN" ]]; then
  SERVICE_ID="$(cat "$SERVICE_ID_FILE")"
  [[ -n "$SERVICE_ID" ]] || { echo "The service-id file is empty. Restore it before installing the driver." >&2; exit 78; }
  cp "$OUT" "$INSTALL_BIN/agent-kakao-driver"
  echo "installed $INSTALL_BIN/agent-kakao-driver"
fi
