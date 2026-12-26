#!/usr/bin/env bash
# Build the native accessibility driver: a Swift package (the AX shell plus
# the DriverCore library that `swift test` covers), no dependencies.
#
#   helpers/maru-kakao-driver/build.sh [--no-install]
#
# Produces target/maru-kakao-driver and, when the relay is installed, a copy
# next to the relay binary in ~/.maru-kakao-relay/bin so `files.helper: auto`
# finds it. deploy/setup.sh builds through this script with
# --no-install and then signs the result.
#
# --no-install (or MARU_KAKAO_DRIVER_NO_INSTALL=1) skips that copy. An unsigned
# build dropped over the installed helper loses its Accessibility grant and
# breaks the next collection pass, so use it whenever you are only testing a
# build.
set -euo pipefail

NO_INSTALL="${MARU_KAKAO_DRIVER_NO_INSTALL:-0}"
[[ "${1:-}" == "--no-install" ]] && NO_INSTALL=1

HELPER_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="$HELPER_DIR/target/maru-kakao-driver"
INSTALL_BIN="$HOME/.maru-kakao-relay/bin"

command -v swift >/dev/null 2>&1 || {
  echo "swift not found — install Xcode command line tools: xcode-select --install" >&2
  exit 1
}

swift build -c release --package-path "$HELPER_DIR" --product maru-kakao-driver
BIN_PATH="$(swift build -c release --package-path "$HELPER_DIR" --show-bin-path)"
mkdir -p "$HELPER_DIR/target"
cp "$BIN_PATH/maru-kakao-driver" "$OUT"
echo "built $OUT"

if [[ "$NO_INSTALL" == "1" ]]; then
  echo "not installing (--no-install); run it from $OUT"
elif [[ -d "$INSTALL_BIN" ]]; then
  cp "$OUT" "$INSTALL_BIN/maru-kakao-driver"
  echo "installed $INSTALL_BIN/maru-kakao-driver"
fi
