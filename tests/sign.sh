#!/usr/bin/env bash
# Exercise the signing decisions without a real identity or a macOS keychain.
set -euo pipefail
root="$(mktemp -d "${TMPDIR:-/tmp}/relay-sign-test.XXXXXXXX")"
trap 'rm -rf "$root"' EXIT
test_deploy="$root/deploy"
test_identity="test-signing-identity"
mkdir -p "$test_deploy"
cp deploy/sign.sh "$test_deploy/sign.sh"
printf '%s\n' "$test_identity" > "$test_deploy/service-id"

empty_deploy="$root/empty-deploy"
mkdir -p "$empty_deploy"
cp deploy/setup.sh "$empty_deploy/setup.sh"
: > "$empty_deploy/service-id"
set +e
output="$(HOME="$root/empty-home" bash "$empty_deploy/setup.sh" 2>&1)"
result=$?
set -e
[[ "$result" -eq 78 ]]
[[ "$output" == *"service ID is undecided; setup is disabled"* ]]
[[ ! -e "$root/empty-home/.agent-kakao-relay" ]]

exercise() (
  export HOME="$root" TMPDIR="$root"
  scenario="$1"
  uname() { echo Darwin; }
  openssl() { echo openssl >> "$root/actions"; }
  codesign() {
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
          reuse) echo "1) ABC \"$test_identity\"" ;;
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
  [[ "$result" -ne 0 && ! -s "$root/actions" ]]
done
exercise reuse > "$root/output"
[[ "$(sort -u "$root/actions")" == codesign ]]
: > "$root/actions"
exercise create > "$root/output"
[[ "$(sort -u "$root/actions")" == "$(printf 'codesign\nimport\nopenssl')" ]]
echo "sign.sh: synthetic checks passed"
