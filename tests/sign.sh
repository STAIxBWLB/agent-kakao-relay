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
for cmd in bash cat chmod cmp cp dirname head id ln mkdir mktemp perl readlink rm rmdir sed shasum; do
  ln -s "$(command -v "$cmd")" "$mock/$cmd"
done
ln -s "$(command -v mv)" "$mock/real-mv"
cat > "$mock/mv" <<'MOVE'
#!/bin/bash
if [[ "$1" == "$HOME"/.agent-kakao-relay/.akakao-install.*/bin && -f "$HOME/fail-publish" ]]; then exit 1; fi
exec real-mv "$@"
MOVE
chmod +x "$mock/mv"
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
if [[ -f "$HOME/fail-sign" && "${1##*/}" == agent-kakao-driver ]]; then exit 1; fi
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
# A legacy profile without a receipt is never silently adopted.
expect_exit 1 "$test_deploy/setup.sh" <<< yes
grep -q 'installed.sha256' "$root/output"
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
profile="$HOME/.agent-kakao-relay"
relay=agent-kakao-relay
helper=agent-kakao-driver
receipt="$bin/installed.sha256"
mkdir "$profile/state" "$root/old"
echo 'sync_root: ~/example' > "$profile/config.yaml"
printf 'sample' > "$profile/ui.token"
printf '{"sample":true}' > "$profile/state/dedupe.json"
printf 'keep unrelated profile file\n' > "$profile/keep.dat"
for file in config.yaml ui.token state/dedupe.json keep.dat; do
  cp "$profile/$file" "$root/old/${file##*/}"
done
# Keep hard links outside the profile to detect even a byte-identical replacement.
for file in "$relay" "$helper" installed.sha256; do ln "$bin/$file" "$root/old/$file"; done
unchanged() {
  for file in "$relay" "$helper" installed.sha256; do
    [[ "$bin/$file" -ef "$root/old/$file" ]] || exit 1
  done
  (cd "$bin" && shasum -a 256 "$relay" "$helper" | cmp - installed.sha256)
}
expect_exit 0 "$test_deploy/setup.sh" <<< 예
grep -q 'Already installed' "$root/output"
unchanged

# Change both staged programs. Cancellation must precede any build or signing.
echo '# new build' >> "$root/target/release/$relay"
echo 'new driver' > "$HOME/swift-bin/$helper"
: > "$HOME/calls"
expect_exit 0 "$test_deploy/setup.sh" <<< no
unchanged
[[ ! -s "$HOME/calls" ]] || exit 1

# Do not replace a busy installation, other files, links or a modified binary.
(
  exec 8< "$receipt"
  perl -MFcntl=:flock -e 'flock(STDIN, LOCK_EX | LOCK_NB) or die' <&8
  expect_exit 1 "$test_deploy/setup.sh" <<< yes
  grep -q 'busy' "$root/output"
)
touch "$bin/.other"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
rm "$bin/.other"
for file in "$relay" "$helper" installed.sha256; do
  mv "$bin/$file" "$root/actual"
  ln -s "$root/actual" "$bin/$file"
  expect_exit 1 "$test_deploy/setup.sh" <<< yes
  [[ -L "$bin/$file" ]] || exit 1
  rm "$bin/$file"
  mv "$root/actual" "$bin/$file"
done
mv "$bin/$helper" "$root/actual"
cp "$HOME/swift-bin/$helper" "$bin/$helper"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
cmp "$HOME/swift-bin/$helper" "$bin/$helper"
mv "$root/actual" "$bin/$helper"
unchanged

touch "$HOME/fail-sign"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
rm "$HOME/fail-sign"
unchanged

# A prior interruption leaves an explicit recovery point, even with no bin.
mv "$bin" "$profile/bin.previous"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
grep -q 'bin.previous' "$root/output"
mv "$profile/bin.previous" "$bin"
unchanged
# A failed second rename restores the complete old directory.
touch "$HOME/fail-publish"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
rm "$HOME/fail-publish"
unchanged
[[ ! -e "$profile/bin.previous" ]] || exit 1
expect_exit 0 "$test_deploy/setup.sh" <<< yes
grep -q 'Upgraded' "$root/output"
cmp "$root/target/release/$relay" "$bin/$relay"
cmp "$HOME/swift-bin/$helper" "$bin/$helper"
(cd "$bin" && shasum -a 256 "$relay" "$helper" | cmp - installed.sha256)
for file in config.yaml ui.token state/dedupe.json keep.dat; do
  cmp "$profile/$file" "$root/old/${file##*/}"
done
[[ "$(readlink "$link")" == "$bin/$relay" && ! -e "$profile/bin.previous" ]] || exit 1
if grep -Eq '^(launchctl|open) ' "$HOME/calls"; then exit 1; fi

# A missing command link is repairable only for a verified installed pair,
# and repair requires explicit consent without rebuilding or signing.
cp "$bin/$relay" "$root/verified-relay"
cp "$bin/$helper" "$root/verified-driver"
cp "$receipt" "$root/verified-receipt"
rm "$link"
: > "$HOME/calls"
expect_exit 0 "$test_deploy/setup.sh" <<< no
[[ ! -e "$link" && ! -L "$link" && ! -s "$HOME/calls" ]] || exit 1
expect_exit 0 "$test_deploy/setup.sh" <<< yes
[[ -L "$link" && "$(readlink "$link")" == "$bin/$relay" && ! -s "$HOME/calls" ]] || exit 1
cmp "$root/verified-relay" "$bin/$relay"
cmp "$root/verified-driver" "$bin/$helper"
cmp "$root/verified-receipt" "$receipt"

# A missing link does not authorize adoption of a program that fails receipt verification.
rm "$link"
(
  exec 8< "$receipt"
  perl -MFcntl=:flock -e 'flock(STDIN, LOCK_EX | LOCK_NB) or die' <&8
  expect_exit 1 "$test_deploy/setup.sh" <<< yes
  grep -q 'busy' "$root/output"
  [[ ! -e "$link" && ! -L "$link" ]] || exit 1
)
echo tampered > "$bin/$helper"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
[[ ! -e "$link" && ! -L "$link" ]] || exit 1
cp "$root/verified-driver" "$bin/$helper"
cmp "$root/verified-receipt" "$receipt"

# Never overwrite a different command, including a dangling symlink.
echo keep-this-file > "$link"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
[[ "$(cat "$link")" == keep-this-file ]] || exit 1
rm "$link"
ln -s "$root/not-installed" "$link"
expect_exit 1 "$test_deploy/setup.sh" <<< yes
[[ -L "$link" && "$(readlink "$link")" == "$root/not-installed" ]] || exit 1
rm "$link"

# A kept profile with neither bin nor bin.previous gets a fresh pair in bin;
# existing config, UI token and local state remain byte-for-byte intact.
mv "$bin" "$root/missing-bin"
[[ ! -e "$bin" && ! -L "$bin" && ! -e "$profile/bin.previous" && ! -L "$profile/bin.previous" ]] || exit 1
: > "$HOME/calls"
expect_exit 0 "$test_deploy/setup.sh" <<< yes
[[ -x "$bin/$relay" && -x "$bin/$helper" && -f "$receipt" ]] || exit 1
for file in config.yaml ui.token state/dedupe.json keep.dat; do
  cmp "$profile/$file" "$root/old/${file##*/}"
done
[[ -L "$link" && "$(readlink "$link")" == "$bin/$relay" ]] || exit 1
(cd "$bin" && shasum -a 256 "$relay" "$helper" | cmp - "$receipt")
[[ ! -e "$profile/bin.previous" && ! -L "$profile/bin.previous" ]] || exit 1
if grep -Eq '^(launchctl|open) ' "$HOME/calls"; then exit 1; fi
echo "sign.sh: synthetic signing, setup, upgrade and recovery checks passed"
