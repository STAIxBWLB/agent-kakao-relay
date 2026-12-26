#!/usr/bin/env bash
# Exercise the signing decisions without a real identity or a macOS keychain.
set -euo pipefail
root="$(mktemp -d "${TMPDIR:-/tmp}/relay-sign-test.XXXXXXXX")"
trap 'rm -rf "$root"' EXIT

exercise() (
  export HOME="$root" TMPDIR="$root"
  scenario="$1"
  uname() { echo Darwin; }
  openssl() { echo openssl >> "$root/actions"; }
  codesign() {
    echo codesign >> "$root/actions"
    echo 'Authority=maru-kakao-relay'
  }
  security() {
    case "$1" in
      find-identity)
        case "$scenario" in
          failed) return 1 ;;
          ambiguous) echo '1) ABC "maru-kakao-relay"'
                     echo '2) DEF "maru-kakao-relay"' ;;
          create) if [[ -e "$root/imported" ]]; then echo '1) ABC "maru-kakao-relay"'; fi ;;
          reuse) echo '1) ABC "maru-kakao-relay"' ;;
        esac ;;
      import)
        [[ "$*" == *" -T /usr/bin/codesign" ]] || exit 1
        touch "$root/imported"
        echo import >> "$root/actions" ;;
      *) echo unexpected >> "$root/actions"; exit 1 ;;
    esac
  }
  source deploy/sign.sh "$root/binary"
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
