#!/usr/bin/env bash
# The sole credential-bearing step. Never run the programs being signed.
set -euo pipefail
set +x
umask 077
[[ "${GITHUB_ACTIONS:-}" == true && "${GITHUB_EVENT_NAME:-}" == workflow_dispatch &&
   "${GITHUB_REF:-}" == refs/tags/v* && "${GITHUB_REF_PROTECTED:-}" == true ]] ||
  { echo 'Use the protected release workflow on a reviewed version tag.' >&2; exit 1; }
for name in APPLE_TEAM_ID APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD KEYCHAIN_PASSWORD \
            APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID; do
  [[ -n "${!name:-}" ]] || { echo "Missing $name. Configure all release values." >&2; exit 1; }
  # Pass each value explicitly to its native consumer. Child processes
  # (including the signature verifier) never inherit these credentials.
  export -n "${name?}"
done
[[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || exit 1
root="${1:?directory with first and second builds required}"
service="$(cat deploy/service-id)"
[[ "$service" =~ ^[a-zA-Z0-9.-]+$ ]] || exit 1
work="$(mktemp -d "${RUNNER_TEMP:?}/relay-sign.XXXXXXXX")"
keychain="$work/signing.keychain-db"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$work/identity.p12"
case "$APPLE_API_KEY" in
  '-----BEGIN PRIVATE KEY-----'*) printf '%s\n' "$APPLE_API_KEY" > "$work/key.p8" ;;
  *) printf '%s' "$APPLE_API_KEY" | tr -d '[:space:]' | base64 --decode > "$work/key.p8" ;;
esac
unset APPLE_CERTIFICATE APPLE_API_KEY
grep -Fxq -- '-----BEGIN PRIVATE KEY-----' "$work/key.p8"
security create-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security set-keychain-settings -t 3600 -u "$keychain"
security import "$work/identity.p12" -f pkcs12 -k "$keychain" \
  -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "$KEYCHAIN_PASSWORD" "$keychain" >/dev/null
unset KEYCHAIN_PASSWORD APPLE_CERTIFICATE_PASSWORD
identity="$(security find-identity -v -p codesigning "$keychain" |
  awk '/"Developer ID Application:/ {print $2}')"
[[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] ||
  { echo "Expected one Developer ID Application identity." >&2; exit 1; }

for program in agent-kakao-relay agent-kakao-driver; do
  identifier="$service"
  if [[ "$program" == agent-kakao-driver ]]; then identifier="$service.driver"; fi
  for build in first second; do
    binary="$root/$build/$program"
    [[ -f "$binary" && ! -L "$binary" ]]
    chmod 755 "$binary"
    codesign --keychain "$keychain" --force --options runtime --timestamp \
      --identifier "$identifier" --sign "$identity" "$binary"
    deploy/verify-release.sh "$binary" "$identifier" "$APPLE_TEAM_ID" --signature-only \
      > "$work/$build.requirement"
  done
  cmp "$work/first.requirement" "$work/second.requirement" ||
    { echo "Designated requirement changed across builds of $program." >&2; exit 1; }
done

# Submit exactly the pair to be shipped, never the second build or key files.
mkdir "$work/programs"
cp "$root/first/agent-kakao-relay" "$root/first/agent-kakao-driver" "$work/programs/"
ditto -c -k --keepParent "$work/programs" "$work/programs.zip"
xcrun notarytool submit "$work/programs.zip" --key "$work/key.p8" \
  --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID" \
  --wait --output-format json > "$work/submission.json"
jq -e '.status == "Accepted"' "$work/submission.json" >/dev/null ||
  { echo "Notarization was not accepted. Review the submission privately." >&2; exit 1; }
