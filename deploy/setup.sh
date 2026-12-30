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
previous="$INSTALL_DIR/bin.previous"
verify_install() {
  local file
  [[ ! -L "$INSTALL_DIR" && -d "$INSTALL_DIR" && -O "$INSTALL_DIR" ]] ||
    die "Check the profile owner and directory links / 프로필 소유자와 링크를 확인하세요."
  if [[ -e "$previous" || -L "$previous" ]]; then
    die "Interrupted upgrade. Check bin.previous and follow README recovery steps / 이전 설치 폴더를 확인하고 README에 따라 복구하세요."
  fi
  [[ ! -L "$BIN_DIR" && -d "$BIN_DIR" && -O "$BIN_DIR" ]] ||
    die "Check the bin folder and its owner / bin 폴더와 소유자를 확인하세요."
  [[ ! -L "$BIN_DIR/installed.sha256" && -f "$BIN_DIR/installed.sha256" ]] ||
    die "Missing bin/installed.sha256. Back up the profile and follow README upgrade steps / 설치 기록이 없습니다. 프로필을 백업하고 README를 확인하세요."
  for file in "$BIN" "$BIN_DIR/agent-kakao-driver" "$BIN_DIR/installed.sha256"; do
    [[ ! -L "$file" && -f "$file" && -O "$file" ]] ||
      die "Check program and receipt ownership and links / 프로그램과 설치 기록의 소유자 및 링크를 확인하세요."
  done
  # Never remove unrelated files when retiring the old directory.
  (shopt -s dotglob nullglob; files=("$BIN_DIR"/*); [[ ${#files[@]} == 3 ]]) ||
    die "Move unrelated files out of bin first / bin 안의 다른 파일을 먼저 옮기세요."
  if [[ ! -x "$BIN" || ! -x "$BIN_DIR/agent-kakao-driver" ]] ||
     ! (cd "$BIN_DIR" && shasum -a 256 agent-kakao-relay agent-kakao-driver | cmp -s - installed.sha256); then
    die "Check program permissions and hashes against installed.sha256 / 프로그램 실행 권한과 installed.sha256에 기록된 해시를 확인하세요."
  fi
}

# Shown before a fresh pair is installed, with or without a kept profile.
notice() {
  log "Unofficial tool, not affiliated with Kakao. Using it may get your account restricted. Read Risks in README.md first."
  log "카카오와 관련 없는 비공식 도구입니다. 사용하면 계정 이용이 제한될 수 있습니다. README.ko.md의 위험 항목을 먼저 읽으세요."
}

release=false
if [[ -e "$BUNDLE_DIR/bin" || -L "$BUNDLE_DIR/bin" || -e "$BUNDLE_DIR/team-id" || ! -f "$BUNDLE_DIR/sign.sh" ]]; then
  release=true
fi
upgrade=false
recover_profile=false
restore_link=false
if [[ -e "$INSTALL_DIR" || -L "$INSTALL_DIR" ]]; then
  if [[ ! -e "$BIN_DIR" && ! -L "$BIN_DIR" && ! -e "$previous" && ! -L "$previous" ]]; then
    [[ ! -L "$INSTALL_DIR" && -d "$INSTALL_DIR" && -O "$INSTALL_DIR" ]] ||
      die "Check the profile owner and directory links / 프로필 소유자와 링크를 확인하세요."
    recover_profile=true
    notice
    log "The profile has no bin directory. Install a new pair and keep its other files? / 프로필에 bin 폴더가 없습니다. 다른 파일을 유지하고 새 실행 파일을 설치할까요?"
  else
    verify_install
    upgrade=true
    if [[ ! -e "$AKAKAO_LINK" && ! -L "$AKAKAO_LINK" ]]; then
      restore_link=true
      log "The installed pair and receipt verify. Restore the missing akakao link? / 설치한 프로그램과 기록이 확인되었습니다. 없는 akakao 링크를 복구할까요?"
    else
      log "Stop the relay and its login job first. Upgrade both programs? No service will be started or restarted."
      log "릴레이와 로그인 작업을 먼저 중지하세요. 두 프로그램을 업데이트할까요? 서비스를 시작하거나 재시작하지 않습니다."
    fi
  fi
else
  notice
  log "Install the relay, driver and akakao link? / 릴레이, 드라이버와 akakao 링크를 설치할까요?"
fi
if ! $restore_link; then
  if $release; then
    log "Verify both Developer ID signatures and notarization before installation / 설치 전에 두 프로그램의 Developer ID 서명과 공증을 확인합니다."
  else
    log "Source builds use a local signing identity in your login keychain / 소스 빌드는 로그인 키체인의 로컬 서명 인증서를 사용합니다."
  fi
fi
log "Type yes to confirm / 동의하면 예를 입력하세요."
if ! IFS= read -r consent || [[ "$consent" != yes && "$consent" != 예 ]]; then
  log "Cancelled / 취소했습니다."
  exit 0
fi

# The daemon, onboarding and uninstall lock the receipt. The shell keeps
# both open file descriptions locked through the directory replacement.
lock_receipt() {
  perl -MFcntl=:flock -e '
    flock(STDIN, LOCK_EX | LOCK_NB) or exit 1;
    my @opened = stat STDIN;
    my @current = lstat $ARGV[0];
    exit 1 unless @current && $opened[0] == $current[0] && $opened[1] == $current[1];
  ' "$1" || die "Installation busy or changed. Stop the relay and retry / 설치 중이거나 변경됐습니다. 릴레이를 중지하고 다시 시도하세요."
}
stage_parent="$HOME"
if $upgrade; then
  exec 9< "$BIN_DIR/installed.sha256"
  lock_receipt "$BIN_DIR/installed.sha256" <&9
  stage_parent="$INSTALL_DIR"
fi

if $restore_link; then
  # Hold the receipt lock while rechecking and restoring only an absent link.
  verify_install
  check_akakao_link
  if [[ ! -e "$AKAKAO_LINK" && ! -L "$AKAKAO_LINK" ]]; then
    mkdir -p "$(dirname "$AKAKAO_LINK")"
    ln -s "$BIN" "$AKAKAO_LINK" || die "Could not restore the akakao link / akakao 링크를 복구하지 못했습니다."
  fi
  next_steps
  exit 0
fi

# Stage both programs and the receipt before changing the profile.
stage="$(mktemp -d "$stage_parent/.akakao-install.XXXXXXXX")"
trap 'rm -rf "$stage"' EXIT
BIN_DIR="$stage/bin"
BIN="$BIN_DIR/agent-kakao-relay"
mkdir "$BIN_DIR"
if $release; then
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

for program in "$BIN" "$BIN_DIR/agent-kakao-driver"; do
  [[ -f "$program" && ! -L "$program" && -x "$program" ]] ||
    die "Check staged program permissions / 준비한 실행 파일의 권한을 확인하세요."
done
(cd "$BIN_DIR" && shasum -a 256 agent-kakao-relay agent-kakao-driver > installed.sha256)
# Refuse a profile or link created by another process during the build.
BIN_DIR="$INSTALL_DIR/bin"
BIN="$BIN_DIR/agent-kakao-relay"
check_akakao_link
upgrade_install() {
  verify_install
  if cmp -s "$stage/bin/installed.sha256" "$BIN_DIR/installed.sha256"; then
    log "Already installed. No changes / 이미 설치되어 있습니다. 변경 사항이 없습니다."
    return
  fi
  lock_receipt "$BIN_DIR/installed.sha256" <&9
  exec 8< "$stage/bin/installed.sha256"
  lock_receipt "$stage/bin/installed.sha256" <&8
  # Each rename moves a complete pair with its receipt. The old directory
  # stays outside the disposable stage until the new pair is in place.
  mv "$BIN_DIR" "$previous"
  if ! mv "$stage/bin" "$BIN_DIR"; then
    if [[ ! -e "$BIN_DIR" && ! -L "$BIN_DIR" ]]; then
      mv "$previous" "$BIN_DIR" || die "Restore bin.previous as bin / bin.previous를 bin으로 복구하세요."
    fi
    die "Upgrade failed. Check bin before retrying / 업데이트 실패. bin 폴더를 확인하세요."
  fi
  rm "$previous/agent-kakao-relay" "$previous/agent-kakao-driver" "$previous/installed.sha256"
  rmdir "$previous"
  log "Upgraded. Start the relay when ready / 업데이트했습니다. 준비되면 릴레이를 시작하세요."
}

if $upgrade; then
  upgrade_install
else
  if $recover_profile; then
    [[ ! -L "$INSTALL_DIR" && -d "$INSTALL_DIR" && -O "$INSTALL_DIR" &&
       ! -e "$BIN_DIR" && ! -L "$BIN_DIR" && ! -e "$previous" && ! -L "$previous" ]] ||
      die "Profile changed during setup. Keep it and review its files / 설치 중 프로필이 바뀌었습니다. 파일을 보존하고 확인하세요."
  else
    [[ ! -e "$INSTALL_DIR" && ! -L "$INSTALL_DIR" ]] ||
      die "Profile appeared during setup. Keep it and review its files / 설치 중 프로필이 생겼습니다. 파일을 보존하고 확인하세요."
    mkdir "$INSTALL_DIR"
  fi
  mv "$stage/bin" "$BIN_DIR"
  if [[ ! -L "$AKAKAO_LINK" ]]; then
    mkdir -p "$(dirname "$AKAKAO_LINK")"
    ln -s "$BIN" "$AKAKAO_LINK"
  fi
fi
next_steps
