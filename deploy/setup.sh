#!/usr/bin/env bash
# setup.sh: agent-kakao-relay installer (idempotent)
#
# 한 번 실행하면 relay 바이너리 설치, KakaoTalk 설치, config 시드, 데이터 폴더
# 생성, launchd 등록까지 끝난다. GUI 권한/로그인 단계는 스크립트가 열어주는
# 화면에서 직접 승인해야 한다.
#
# 주의: config가 없으면 예제 config를 복사하고 바로 서비스를 시작한다. 예제의 방
# 12개는 지어낸 이름이고 모두 enabled: true다. 내 방으로 바꾼 config를
# ~/.agent-kakao-relay/config.yaml에 먼저 두고 실행하는 것을 권한다.
#
# 사용: ./setup.sh [--with-pmset]
#   --with-pmset  sudo pmset으로 절전 해제까지 적용 (암호 입력 필요)

set -euo pipefail

BUNDLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="$HOME/.agent-kakao-relay"
BIN_DIR="$INSTALL_DIR/bin"
BIN="$BIN_DIR/agent-kakao-relay"
CONFIG="$INSTALL_DIR/config.yaml"
SERVICE_ID="$(cat "$BUNDLE_DIR/service-id")"
[[ -n "$SERVICE_ID" ]] || { printf '%s\n' "service ID is undecided; setup is disabled" >&2; exit 78; }
PLIST="$HOME/Library/LaunchAgents/$SERVICE_ID.plist"
ARCH="$(uname -m)"

log()  { printf '\033[1;34m[setup]\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m[주의]\033[0m %s\n' "$*"; }
die()  { printf '\033[1;31m[실패]\033[0m %s\n' "$*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS 전용 스크립트입니다."

# 1. Homebrew
if ! command -v brew >/dev/null 2>&1; then
  die "Homebrew가 없습니다. https://brew.sh 안내로 설치 후 다시 실행하세요:
  /bin/bash -c \"\$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\""
fi
log "Homebrew 확인: $(brew --version | head -1)"

# 2. KakaoTalk
if ! ls /Applications/KakaoTalk.app >/dev/null 2>&1; then
  log "KakaoTalk 설치 (brew cask)"
  brew install --cask kakaotalk || warn "KakaoTalk cask 설치 실패. 수동 설치 필요"
else
  log "KakaoTalk 확인"
fi

# 3. relay 바이너리
mkdir -p "$BIN_DIR" "$INSTALL_DIR/state"
if [[ -x "$BUNDLE_DIR/bin/agent-kakao-relay-$ARCH" ]]; then
  log "번들 바이너리 설치 ($ARCH)"
  cp "$BUNDLE_DIR/bin/agent-kakao-relay-$ARCH" "$BIN"
  chmod +x "$BIN"
elif command -v cargo >/dev/null 2>&1 && [[ -f "$BUNDLE_DIR/../Cargo.toml" ]]; then
  log "소스 빌드 (cargo)"
  (cd "$BUNDLE_DIR/.." && cargo build --release)
  cp "$BUNDLE_DIR/../target/release/agent-kakao-relay" "$BIN"
else
  die "설치할 바이너리가 없습니다. bin/agent-kakao-relay-$ARCH 가 번들에 없고 cargo도 없습니다.
  Clone this repository and run cargo build --release from its root."
fi
# Gatekeeper quarantine 제거 (다른 맥에서 복사해 온 경우)
xattr -d com.apple.quarantine "$BIN" 2>/dev/null || true

# Installation remains gated until a release identity is approved.
"$BUNDLE_DIR/sign.sh" "$BIN"

"$BIN" --help >/dev/null 2>&1 || die "바이너리 실행 실패. Gatekeeper에 막혔다면: 시스템 설정 > 개인정보 보호 및 보안에서 허용"
log "relay 바이너리: $BIN"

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
  log "agent-kakao-driver 설치: $BIN_DIR/agent-kakao-driver (Accessibility 권한을 relay와 별도로 한 번 허용해야 한다)"
else
  die "agent-kakao-driver를 빌드할 수 없습니다. 드라이버는 유일한 리더라 없으면 수집이 전부 멈춥니다. xcode-select --install 로 Xcode command line tools를 설치한 뒤 setup.sh를 다시 실행하세요."
fi

# Install the short command without replacing an existing user command. The
# link is created only when no path occupies it, or when it already points to
# this installation's relay binary.
AKAKAO_LINK="$HOME/.local/bin/akakao"
if [[ -L "$AKAKAO_LINK" ]]; then
  [[ "$(readlink "$AKAKAO_LINK")" == "$BIN" ]] \
    || die "refusing to replace existing symlink: $AKAKAO_LINK"
elif [[ -e "$AKAKAO_LINK" ]]; then
  die "refusing to replace existing path: $AKAKAO_LINK"
else
  mkdir -p "$(dirname "$AKAKAO_LINK")"
  ln -s "$BIN" "$AKAKAO_LINK"
fi
log "akakao link: $AKAKAO_LINK"

# 4. config 시드 (기존 config 보존)
if [[ ! -f "$CONFIG" ]]; then
  if [[ -f "$BUNDLE_DIR/config.example.yaml" ]]; then
    install -m 600 "$BUNDLE_DIR/config.example.yaml" "$CONFIG"
  else
    "$BIN" >/dev/null 2>&1 & sleep 1; kill $! 2>/dev/null || true  # 첫 실행 시 자동 시드
    [[ -f "$CONFIG" ]] || die "config 시드 실패: $CONFIG"
  fi
  log "config 시드: $CONFIG (send 전부 비활성)"
  warn "chats의 방 12개는 지어낸 예시이며 모두 켜져 있습니다. 내 방 이름으로 바꾸세요: $CONFIG"
else
  log "기존 config 유지: $CONFIG"
fi

# 5. 데이터 폴더: config의 sync_root (못 읽으면 예제 config의 기본값)
BUS_ROOT="$(sed -n 's/^sync_root:[[:space:]]*//p' "$CONFIG" | head -1 \
  | sed -e 's/[[:space:]]#.*$//' -e 's/[[:space:]]*$//' -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/")"
[[ -n "$BUS_ROOT" ]] || BUS_ROOT="$HOME/kakao-relay-data"
# shellcheck disable=SC2088  # the literal ~ from the config is what is compared
if [[ "$BUS_ROOT" == "~" || "$BUS_ROOT" == "~/"* ]]; then BUS_ROOT="$HOME${BUS_ROOT:1}"; fi
mkdir -p "$BUS_ROOT/status" "$BUS_ROOT/rooms" "$BUS_ROOT/messages" \
         "$BUS_ROOT/media/_incoming" \
         "$BUS_ROOT/outbox/pending" "$BUS_ROOT/outbox/attachments" "$BUS_ROOT/outbox/done"
log "데이터 폴더: $BUS_ROOT"

# 6. launchd 등록
# This block remains gated above until its service identifier is approved.
"$BIN" install >/dev/null
if launchctl bootstrap "gui/$(id -u)" "$PLIST" 2>/dev/null; then
  log "launchd 등록 (bootstrap): $SERVICE_ID"
else
  launchctl unload "$PLIST" 2>/dev/null || true
  launchctl load "$PLIST"
  log "launchd 등록 (load): $SERVICE_ID"
fi

# 7. 절전 해제 (옵션)
if [[ "${1:-}" == "--with-pmset" ]]; then
  log "pmset 적용: sleep 0, displaysleep 15, powernap off"
  sudo pmset -a sleep 0 displaysleep 15 powernap 0
else
  warn "절전 해제는 수동 단계입니다: sudo pmset -a sleep 0 displaysleep 15 (또는 --with-pmset)"
fi

# 8. Accessibility 안내 화면 열기
log "Accessibility 설정 화면을 엽니다. agent-kakao-relay, agent-kakao-driver (또는 터미널)을 허용하세요."
open "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility" || true

cat <<EOF

================================================================
다음 GUI 단계를 완료하세요 (README.ko.md 참조):
  1. Accessibility: agent-kakao-relay, agent-kakao-driver 허용 (지금 열린 화면)
  2. KakaoTalk 실행 -> 로그인 (주의: 다른 맥의 카카오톡은 로그아웃될 수 있음)
  3. 파일 수집을 켤 때만: KakaoTalk의 다운로드 폴더와 config의
     files.download_dir를 같은 폴더로 지정
  4. http://127.0.0.1:8787 에서 관리 방 선택 또는 정확한 이름 검증 후 추가
================================================================
EOF

# 9. 자가 점검 (doctor): Accessibility/Automation 프롬프트가 지금 뜬다.
# 위 1번 화면이 열려 있고 사람이 맥 앞에 있는 지금이 승인하기 가장 좋은 순간이다.
log "doctor 점검 실행 중 (권한 프롬프트가 뜨면 지금 허용하세요)..."
"$BIN" doctor || warn "doctor가 문제를 보고했습니다. 권한 문제이거나 KakaoTalk 상태(로그인 화면, 실행 안 됨)일 수 있으니 위 출력의 Attention 항목과 'KakaoTalk' 줄을 확인하고, 권한을 허용하거나 로그인한 뒤 재실행: $BIN doctor"
