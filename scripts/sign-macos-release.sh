#!/usr/bin/env bash
# The sole credential-bearing step. Never run the programs being signed.
set -euo pipefail
set +x
umask 077
[[ "${CI:-}" == true && "${GITHUB_ACTIONS:-}" == true &&
   "${RUNNER_ENVIRONMENT:-}" == github-hosted && "${RUNNER_OS:-}" == macOS &&
   "${GITHUB_EVENT_NAME:-}" == workflow_dispatch &&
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
original=()
restore=false
set_search_list() {
  if [[ ${#original[@]} -gt 0 ]]; then set -- "$@" "${original[@]}"; fi
  security list-keychains -d user -s "$@"
}
cleanup() {
  local result=$?
  trap - EXIT
  if $restore; then
    set_search_list || { echo "Could not restore the runner keychain list." >&2; result=1; }
    security delete-keychain "$keychain" >/dev/null 2>&1 || result=1
  fi
  rm -rf "$work"
  exit "$result"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$work/identity.p12"
case "$APPLE_API_KEY" in
  '-----BEGIN PRIVATE KEY-----'*) printf '%s\n' "$APPLE_API_KEY" > "$work/key.p8" ;;
  *) printf '%s' "$APPLE_API_KEY" | tr -d '[:space:]' | base64 --decode > "$work/key.p8" ;;
esac
unset APPLE_CERTIFICATE APPLE_API_KEY
grep -Fxq -- '-----BEGIN PRIVATE KEY-----' "$work/key.p8"
# Save the list before create-keychain, which can itself change it.
security list-keychains -d user > "$work/original"
quoted='^[[:space:]]*"([^"]+)"[[:space:]]*$'
while IFS= read -r entry; do
  [[ "$entry" =~ $quoted ]] || { echo "Cannot read the runner keychain list." >&2; exit 1; }
  original+=("${BASH_REMATCH[1]}")
done < "$work/original"
restore=true
security create-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
set_search_list "$keychain"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security set-keychain-settings -t 3600 -u "$keychain"
security import "$work/identity.p12" -f pkcs12 -k "$keychain" \
  -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
  -k "$KEYCHAIN_PASSWORD" "$keychain" >/dev/null
unset KEYCHAIN_PASSWORD APPLE_CERTIFICATE_PASSWORD
# Match Apple's Developer ID G2 certificate by its DER digest, never by
# the common name alone. Do not change persistent trust settings.
g2=f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a
security find-certificate -a -Z -c 'Developer ID Certification Authority' > "$work/intermediates" || {
  # errSecItemNotFound means the intermediate must be fetched.
  [[ $? == 44 ]] || { echo "Cannot check the Developer ID G2 intermediate." >&2; exit 1; }
}
if ! grep -Fxiq "SHA-256 hash: $g2" "$work/intermediates"; then
  cert="$work/DeveloperIDG2CA.cer"
  curl -fsS --proto '=https' --max-time 30 https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer > "$cert" ||
    { echo "Cannot fetch the Developer ID G2 intermediate from Apple." >&2; exit 1; }
  digest="$(shasum -a 256 "$cert")"
  [[ "${digest%% *}" == "$g2" ]] ||
    { echo "Developer ID G2 SHA-256 mismatch. Verify the Apple certificate before retrying." >&2; exit 1; }
  security import "$cert" -k "$keychain" >/dev/null
fi
identity="$(security find-identity -v -p codesigning "$keychain" |
  awk '/"Developer ID Application:/ {print $2}')"
[[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] ||
  { echo "Expected one Developer ID Application identity." >&2; exit 1; }

for program in agent-kakao-relay agent-kakao-driver; do
  identifier="$service"
  if [[ "$program" == agent-kakao-driver ]]; then identifier="$service.driver"; fi
  for build in first second; do
    binary="$root/$build/$program"
    [[ -f "$binary" && ! -L "$binary" ]] ||
      { echo "Expected a regular file for $program. Rebuild the unsigned candidate." >&2; exit 1; }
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
