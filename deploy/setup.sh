#!/usr/bin/env bash
# Install the programs only. The relay handles consent for data and startup.
# 이 단계는 프로그램만 설치합니다. 방 수집과 로그인 등록은 따로 동의합니다.

set -euo pipefail
umask 077

BUNDLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="$HOME/.agent-kakao-relay"
BIN_DIR="$INSTALL_DIR/bin"
BIN="$BIN_DIR/agent-kakao-relay"
SERVICE_ID="$(cat "$BUNDLE_DIR/service-id")"
[[ -n "$SERVICE_ID" ]] || { printf '%s\n' "The service-id file is empty. Restore it before setup." >&2; exit 78; }
ARCH="$(uname -m)"

log()  { printf '\033[1;34m[setup]\033[0m %s\n' "$*"; }
die()  { printf '\033[1;31m[실패]\033[0m %s\n' "$*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS required / macOS 전용입니다."
[[ $# == 0 ]] || die "Usage / 사용법: ./setup.sh"

# Refuse conflicts before installation or signing changes the Mac.
AKAKAO_LINK="$HOME/.local/bin/akakao"
check_akakao_link() {
  if [[ -L "$AKAKAO_LINK" ]]; then
    [[ "$(readlink "$AKAKAO_LINK")" == "$BIN" ]] && return 0
  elif [[ ! -e "$AKAKAO_LINK" ]]; then
    return 0
  fi
  die "Please move or remove the existing command at $AKAKAO_LINK before running setup again"
}
check_akakao_link

next_steps() {
  log "Run / 실행: $AKAKAO_LINK permissions"
  log "Choose a room and data folder / 방 및 저장 경로 선택: $AKAKAO_LINK setup --lang en"
  log "한국어 안내: $AKAKAO_LINK setup --lang ko"
}
if [[ -e "$INSTALL_DIR" || -L "$INSTALL_DIR" ]]; then
  if [[ ! -L "$INSTALL_DIR" && ! -L "$BIN_DIR" && -x "$BIN" && -x "$BIN_DIR/agent-kakao-driver" &&
        -L "$AKAKAO_LINK" && -f "$BIN_DIR/installed.sha256" ]] &&
     (cd "$BIN_DIR" && shasum -a 256 agent-kakao-relay agent-kakao-driver | cmp -s - installed.sha256); then
    log "Already installed. No changes / 이미 설치되어 있습니다. 변경 사항이 없습니다."
    next_steps
    exit 0
  fi
  die "Existing profile kept. Review it before installation / 기존 프로필을 보존했습니다. 설치 전 내용을 확인하세요."
fi
printf '%s\n' "Install the relay, driver and akakao link? Source builds use a local signing identity in your login keychain." \
  "릴레이, 드라이버와 akakao 링크를 설치할까요? 소스 빌드는 로그인 키체인의 로컬 서명 인증서를 사용합니다." \
  "Type yes to confirm / 동의하면 예를 입력하세요."
if ! IFS= read -r consent || [[ "$consent" != yes && "$consent" != 예 ]]; then
  log "Cancelled / 취소했습니다."
  exit 0
fi

# No installation profile exists during build and signing.
stage="$(mktemp -d "$HOME/.akakao-install.XXXXXXXX")"
trap 'rm -rf "$stage"' EXIT
BIN_DIR="$stage/bin"
BIN="$BIN_DIR/agent-kakao-relay"
mkdir "$BIN_DIR"
if [[ -x "$BUNDLE_DIR/bin/agent-kakao-relay-$ARCH" ]]; then
  log "Bundle / 번들 ($ARCH)"
  cp "$BUNDLE_DIR/bin/agent-kakao-relay-$ARCH" "$BIN"
  chmod +x "$BIN"
elif command -v cargo >/dev/null 2>&1 && [[ -f "$BUNDLE_DIR/../Cargo.toml" ]]; then
  log "Building from source / 소스 빌드 (cargo)"
  (cd "$BUNDLE_DIR/.." && cargo build --release)
  cp "$BUNDLE_DIR/../target/release/agent-kakao-relay" "$BIN"
else
  die "Install Rust first. 설치할 바이너리가 없습니다. bin/agent-kakao-relay-$ARCH 가 번들에 없고 cargo도 없습니다.
  Clone this repository and run cargo build --release from its root."
fi
# Use the same local signing identity for both executables.
"$BUNDLE_DIR/sign.sh" "$BIN"

"$BIN" --help >/dev/null 2>&1 || die "바이너리 실행 실패. Gatekeeper에 막혔다면: 시스템 설정 > 개인정보 보호 및 보안에서 허용"
log "Relay ready / 릴레이 준비 완료"

# 3b. agent-kakao-driver (유일한 리더: 상태/채팅 목록/읽기/보내기가 전부 이 드라이버
# 경유. 드라이버가 없으면 모든 수집이 막히므로 설치 실패는 치명적이다).
# Swift 패키지(helpers/agent-kakao-driver/Package.swift)
# 이며 그 안의 build.sh로 빌드한다. tarball 설치는 패키지 소스를 번들 안
# helpers/agent-kakao-driver/에 담아 오고(build-bundle.sh), cargo 소스 빌드는 repo
# 트리를 그대로 쓰므로 번들 경로를 먼저 찾고 없으면 repo 경로로 폴백한다.
DRIVER_DIR="$BUNDLE_DIR/helpers/agent-kakao-driver"
[[ -f "$DRIVER_DIR/Package.swift" ]] || DRIVER_DIR="$BUNDLE_DIR/../helpers/agent-kakao-driver"
if command -v swift >/dev/null 2>&1 && [[ -f "$DRIVER_DIR/Package.swift" ]]; then
  "$DRIVER_DIR/build.sh" --no-install
  cp "$DRIVER_DIR/target/agent-kakao-driver" "$BIN_DIR/agent-kakao-driver"
  "$BUNDLE_DIR/sign.sh" "$BIN_DIR/agent-kakao-driver" "$SERVICE_ID.driver"
  log "Driver ready / 드라이버 준비 완료"
else
  die "Install Swift and Xcode command line tools. agent-kakao-driver를 빌드할 수 없습니다. 드라이버는 유일한 리더라 없으면 수집이 전부 멈춥니다. xcode-select --install 로 Xcode command line tools를 설치한 뒤 setup.sh를 다시 실행하세요."
fi

(cd "$BIN_DIR" && shasum -a 256 agent-kakao-relay agent-kakao-driver > installed.sha256)
# Refuse a profile or link created by another process during the build.
BIN_DIR="$INSTALL_DIR/bin"
BIN="$BIN_DIR/agent-kakao-relay"
check_akakao_link
mkdir "$INSTALL_DIR"
mv "$stage/bin" "$BIN_DIR"
if [[ ! -L "$AKAKAO_LINK" ]]; then
  mkdir -p "$(dirname "$AKAKAO_LINK")"
  ln -s "$BIN" "$AKAKAO_LINK"
fi
next_steps
