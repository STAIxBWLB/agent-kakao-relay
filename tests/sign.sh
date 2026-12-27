#!/usr/bin/env bash
# Exercise the signing decisions without a real identity or a macOS keychain.
set -euo pipefail
root="$(mktemp -d "${TMPDIR:-/tmp}/relay-sign-test.XXXXXXXX")"
trap 'rm -rf "$root"' EXIT
test_deploy="$root/deploy"
test_identity="com.staix.agent-kakao-relay"
mkdir -p "$test_deploy"
cp deploy/sign.sh "$test_deploy/sign.sh"
printf '%s\n' "$test_identity" > "$test_deploy/service-id"

exercise() (
  export HOME="$root" TMPDIR="$root"
  scenario="$1"
  uname() { echo Darwin; }
  openssl() { echo openssl >> "$root/actions"; }
  codesign() {
    if [[ "$1" == --force ]]; then
      [[ "$*" == *" --identifier $test_identity --sign ABC "* ]] || exit 1
    fi
    echo codesign >> "$root/actions"
    echo "Authority=$test_identity"
  }
  security() {
    case "$1" in
      find-identity)
        case "$scenario" in
          failed) return 1 ;;
          ambiguous) echo "1) ABC \"$test_identity\""
                     echo "2) DEF \"$test_identity\"" ;;
          create) if [[ -e "$root/imported" ]]; then echo "1) ABC \"$test_identity\""; fi ;;
          reuse) echo '1) DEF "com-staix-agent-kakao-relay"'
                 echo "2) ABC \"$test_identity\"" ;;
        esac ;;
      import)
        [[ "$*" == *" -T /usr/bin/codesign" ]] || exit 1
        touch "$root/imported"
        echo import >> "$root/actions" ;;
      *) echo unexpected >> "$root/actions"; exit 1 ;;
    esac
  }
  source "$test_deploy/sign.sh" "$root/binary"
)

touch "$root/binary" "$root/actions"
for scenario in ambiguous failed; do
  # Run outside a shell conditional so the script's errexit still applies.
  set +e
  exercise "$scenario" > "$root/output" 2>&1
  result=$?
  set -e
  [[ "$result" -ne 0 && ! -s "$root/actions" ]] || exit 1
done
exercise reuse > "$root/output"
[[ "$(sort -u "$root/actions")" == codesign ]] || exit 1
: > "$root/actions"
exercise create > "$root/output"
[[ "$(sort -u "$root/actions")" == "$(printf 'codesign\nimport\nopenssl')" ]] || exit 1

# Run copies of the source-checkout scripts with an allowlisted PATH. Even a
# missing stub must never reach the real keychain, launchd or applications.
mock="$root/mock"
driver="$root/helpers/agent-kakao-driver"
mkdir -p "$mock" "$driver" "$root/target/release"
cp deploy/setup.sh "$test_deploy/"
cp helpers/agent-kakao-driver/build.sh "$driver/"
touch "$driver/Package.swift" "$root/Cargo.toml"
for cmd in bash cat chmod cmp cp dirname head id ln mkdir mktemp mv readlink rm sed shasum; do
  ln -s "$(command -v "$cmd")" "$mock/$cmd"
done
cat > "$mock/stub" <<'STUB'
#!/bin/bash
set -eu
case "${0##*/}" in
  uname) echo Darwin; exit 0 ;;
  ls) exit 0 ;;
  swift) if [[ "$*" == *--show-bin-path ]]; then echo "$HOME/swift-bin"; fi ;;
  cargo|brew|xattr|open|launchctl|agent-kakao-relay) ;;
  *) exit 1 ;;
esac
echo "${0##*/} $*" >> "$HOME/calls"
STUB
chmod +x "$mock/stub"
for cmd in uname ls swift cargo brew xattr open launchctl; do
  ln -s stub "$mock/$cmd"
done
cp "$mock/stub" "$root/target/release/agent-kakao-relay"

export HOME="$root/home"
mkdir -p "$HOME/swift-bin"
echo mock > "$HOME/swift-bin/agent-kakao-driver"
chmod +x "$HOME/swift-bin/agent-kakao-driver"
isolated() {
  env -i PATH="$mock" HOME="$HOME" TMPDIR="$root" bash "$@"
}
expect_exit() {
  local want="$1" result=0
  shift
  isolated "$@" > "$root/output" 2>&1 || result=$?
  [[ "$result" == "$want" ]] || { cat "$root/output"; exit 1; }
}

: > "$test_deploy/service-id"
expect_exit 78 "$test_deploy/setup.sh"
[[ ! -e "$HOME/.agent-kakao-relay" && ! -e "$HOME/calls" ]] || exit 1
expect_exit 78 "$test_deploy/sign.sh" "$root/binary"
bin="$HOME/.agent-kakao-relay/bin"
mkdir -p "$bin"
echo original > "$bin/agent-kakao-driver"
expect_exit 78 "$driver/build.sh"
[[ "$(cat "$bin/agent-kakao-driver")" == original ]] || exit 1
isolated "$driver/build.sh" --no-install > "$root/output"
cp "$driver/target/agent-kakao-driver" "$root/target/release/"
[[ -x "$root/target/release/agent-kakao-driver" && "$(cat "$root/target/release/agent-kakao-driver")" == mock ]] || exit 1
[[ "$(cat "$bin/agent-kakao-driver")" == original ]] || exit 1

# Record the identifiers passed by setup without invoking a signing tool.
cat > "$test_deploy/sign.sh" <<'SIGN'
#!/bin/bash
echo "sign ${1##*/} ${2:-$(cat "$(dirname "$0")/service-id")}" >> "$HOME/calls"
SIGN
chmod +x "$test_deploy/sign.sh"
label="$test_identity"
printf '%s\n' "$label" > "$test_deploy/service-id"
link="$HOME/.local/bin/akakao"
mkdir -p "$(dirname "$link")"
echo 'sync_root: ~/test-bus' > "$HOME/.agent-kakao-relay/config.yaml"
for kind in file symlink dangling; do
  case "$kind" in
    file) echo original > "$link" ;;
    symlink) ln -s "$root/binary" "$link" ;;
    dangling) ln -s "$root/missing" "$link" ;;
  esac
  : > "$HOME/calls"
  expect_exit 1 "$test_deploy/setup.sh"
  [[ ! -s "$HOME/calls" && ! -e "$bin/agent-kakao-relay" ]] || exit 1
  [[ "$(cat "$bin/agent-kakao-driver")" == original ]] || exit 1
  grep -q 'move or remove' "$root/output"
  case "$kind" in
    file) [[ "$(cat "$link")" == original ]] || exit 1 ;;
    symlink) [[ "$(readlink "$link")" == "$root/binary" ]] || exit 1 ;;
    dangling) [[ "$(readlink "$link")" == "$root/missing" ]] || exit 1 ;;
  esac
  rm "$link"
done
[[ "$(cat deploy/service-id)" == "$label" ]] || exit 1
# An existing account is left in place, even on explicit install consent.
expect_exit 1 "$test_deploy/setup.sh" <<< yes
[[ "$(cat "$bin/agent-kakao-driver")" == original ]] || exit 1
[[ ! -d "$HOME/test-bus" ]] || exit 1
mv "$HOME/.agent-kakao-relay" "$root/previous"
cp config.example.yaml "$test_deploy/config.example.yaml"
: > "$HOME/calls"
expect_exit 0 "$test_deploy/setup.sh" <<< no
[[ ! -s "$HOME/calls" && ! -e "$HOME/.agent-kakao-relay" && ! -L "$link" ]] || exit 1
expect_exit 0 "$test_deploy/setup.sh" <<< yes
[[ "$(readlink "$link")" == "$bin/agent-kakao-relay" ]] || exit 1
grep -Fxq "sign agent-kakao-relay $label" "$HOME/calls"
grep -Fxq "sign agent-kakao-driver $label.driver" "$HOME/calls"
if grep -Eq '^(brew|open|launchctl|xattr) |^agent-kakao-relay (install|doctor|setup)?$' "$HOME/calls"; then exit 1; fi
[[ -f "$bin/installed.sha256" && ! -e "$HOME/.agent-kakao-relay/config.yaml" ]] || exit 1
[[ ! -e "$HOME/.agent-kakao-relay/state" && ! -e "$HOME/Documents" ]] || exit 1
: > "$HOME/calls"
expect_exit 0 "$test_deploy/setup.sh" <<< 예
[[ ! -s "$HOME/calls" ]] || exit 1
echo "sign.sh: synthetic signing, setup and driver checks passed"
