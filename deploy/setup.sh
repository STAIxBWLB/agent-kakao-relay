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
if [[ -e "$BUNDLE_DIR/bin" || -L "$BUNDLE_DIR/bin" || -e "$BUNDLE_DIR/team-id" || ! -f "$BUNDLE_DIR/sign.sh" ]]; then
  # A missing member or damaged signature must never trigger a source build.
  [[ "$ARCH" == arm64 ]] || die "Apple silicon required / Apple silicon Mac에서만 설치할 수 있습니다."
  team="$(cat "$BUNDLE_DIR/team-id")"
  verify="$BUNDLE_DIR/verify-release.sh"
  for program in agent-kakao-relay agent-kakao-driver; do
    identifier="$SERVICE_ID"
    if [[ "$program" == agent-kakao-driver ]]; then identifier="$SERVICE_ID.driver"; fi
    input="$BUNDLE_DIR/bin/$program-$ARCH"
    [[ -f "$input" && ! -L "$input" ]] || die "Missing release program / 배포 파일 누락: $program"
    # Copy quarantine and signatures intact. Verify the actual install bytes
    # before executing anything or moving either file into the profile.
    cp "$input" "$BIN_DIR/$program"
    cmp "$input" "$BIN_DIR/$program"
    "$verify" "$BIN_DIR/$program" "$identifier" "$team" >/dev/null
  done
else
  DRIVER_DIR="$BUNDLE_DIR/../helpers/agent-kakao-driver"
  command -v cargo >/dev/null 2>&1 && [[ -f "$BUNDLE_DIR/../Cargo.toml" ]] ||
    die "Install Rust and use a source checkout. Rust를 설치하고 소스 폴더에서 실행하세요."
  command -v swift >/dev/null 2>&1 && [[ -f "$DRIVER_DIR/Package.swift" ]] ||
    die "Install Swift and Xcode command line tools. Xcode 명령줄 도구를 설치하세요."
  log "Building from source / 소스 빌드"
  (cd "$BUNDLE_DIR/.." && cargo build --locked --release)
  cp "$BUNDLE_DIR/../target/release/agent-kakao-relay" "$BIN"
  "$DRIVER_DIR/build.sh" --no-install
  cp "$DRIVER_DIR/target/agent-kakao-driver" "$BIN_DIR/agent-kakao-driver"
  "$BUNDLE_DIR/sign.sh" "$BIN"
  "$BUNDLE_DIR/sign.sh" "$BIN_DIR/agent-kakao-driver" "$SERVICE_ID.driver"
fi
"$BIN" --help >/dev/null 2>&1 || die "Check archive and signatures / 원본 파일과 서명을 확인하세요."
log "Relay and driver ready / 릴레이와 드라이버 준비 완료"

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
