#!/usr/bin/env bash
# No real credentials, keychain, build tools, launchd or network are reachable
# through the command allowlist used for all release and installer invocations.
set -euo pipefail
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
mock="$root/mock"
repo="$root/repo"
mkdir -p "$mock" "$root/home" "$repo"/{docs,scripts,deploy,vendor/cli-output}
for cmd in bash awk cat chmod cmp cp dirname grep gzip head id install jq ln mkdir mktemp mv \
           perl python3 readlink rm rmdir sed tar tr; do
  ln -s "$(command -v "$cmd")" "$mock/$cmd"
done
ln -s "$(command -v shasum)" "$mock/real-shasum"
# Keep the policy gate out of every credential-bearing workflow path.
if grep -E 'APPLE_|KEYCHAIN_PASSWORD|secrets[.[]|pull_request_target' .github/workflows/ci.yml; then
  echo "PR checks must be credential-free" >&2; exit 1
fi
workflow=.github/workflows/release.yml
grep -Fq 'workflow_dispatch:' "$workflow"
grep -Fq "github.ref_type == 'tag' && startsWith(github.ref, 'refs/tags/v') && github.ref_protected" "$workflow"
grep -Fq 'environment: release-signing' "$workflow"
grep -Fq 'needs: [checks, audit]' "$workflow"
grep -Fq 'run: bash scripts/check.sh' "$workflow"
grep -Fq "if: \"!contains(github.ref_name, '-rc.')\"" "$workflow"
grep -Fq "gh release create \"\$GITHUB_REF_NAME\" --draft --verify-tag" "$workflow"
if grep -E 'pull_request|^  push:|--draft=false|gh release (edit|publish)' "$workflow"; then exit 1; fi
awk '/^  [a-z]+:$/ {job=$1} /secrets[.[]/ {if (job != "sign:") exit 1; n++} END {if (n!=6) exit 1}' "$workflow"
# A synthetic failure in the privacy check must reach the caller before
# the remaining tests or builds. The stub cannot reach Python or Git.
mkdir "$root/fail"
printf '#!/bin/bash\nexit 37\n' > "$root/fail/python3"
chmod +x "$root/fail/python3"
result=0
env -i PATH="$root/fail:$mock" bash scripts/check.sh || result=$?
[[ "$result" == 37 ]]

cp deploy/{service-id,setup.sh,verify-release.sh,build-bundle.sh} "$repo/deploy/"
cp scripts/{build-candidate.sh,sign-macos-release.sh,bundle_links.py} "$repo/scripts/"
cp README*.md LICENSE SECURITY.md REVIEW.md CHANGELOG.md CONTRIBUTING.md THIRD_PARTY_NOTICES.md Cargo.lock "$repo/"
cp docs/native-reader.md "$repo/docs/"
cp vendor/cli-output/LICENSE "$repo/vendor/cli-output/"
printf 'synthetic\n' > "$repo/docs/migration.md"
cat > "$repo/scripts/release_notices.py" <<'PY'
import pathlib, sys
pathlib.Path(sys.argv[2]).write_text("synthetic")
PY
cat > "$root/home/fake-relay" <<'RELAY'
#!/bin/bash
set -eu
if [[ "$1" == install && "${AGENT_KAKAO_RELAY_NO_LAUNCHD:-}" == 1 ]]; then
  [[ "$HOME" == */sample ]]
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$HOME/Library/LaunchAgents/com.staix.agent-kakao-relay.plist" <<EOF
<plist version="1.0"><dict>
<key>Label</key><string>com.staix.agent-kakao-relay</string>
<key>ProgramArguments</key><array><string>$0</string></array>
<key>StandardOutPath</key><string>$HOME/.agent-kakao-relay/state/out.log</string>
<key>StandardErrorPath</key><string>$HOME/.agent-kakao-relay/state/err.log</string>
</dict></plist>
EOF
fi
RELAY
chmod +x "$root/home/fake-relay"

cat > "$mock/tool" <<'STUB'
#!/bin/bash
set -eu
tool="${0##*/}"
g2=f16cd3c54c7f83cea4bf1a3e6a0819c8aaa8e4a1528fd144715f350643d2df3a
last="${!#}"
[[ -z "${APPLE_CERTIFICATE:-}${APPLE_CERTIFICATE_PASSWORD:-}${KEYCHAIN_PASSWORD:-}${APPLE_API_KEY:-}${APPLE_API_KEY_ID:-}${APPLE_API_ISSUER_ID:-}" ]]
case "$tool" in
  uname) if [[ "$1" == -m ]]; then echo arm64; else echo Darwin; fi ;;
  cargo)
    [[ "$*" == 'build --locked --release --jobs 2 --target-dir '* ]]
    mkdir -p "$last/release"
    cp "$HOME/fake-relay" "$last/release/agent-kakao-relay" ;;
  swift)
    [[ "$4" == --scratch-path && "$6" == --jobs && "$7" == 2 ]]
    if [[ "$last" == --show-bin-path ]]; then echo "$5"; exit 0; fi
    mkdir "$5"
    echo 'mock driver' > "$5/agent-kakao-driver" ;;
  security)
    case "$1" in
      list-keychains)
        [[ "$2" == -d && "$3" == user ]]
        if [[ $# == 3 ]]; then
          if [[ "${MODE:-}" == bad-list ]]; then echo unreadable; exit 0; fi
          printf '    "%s"\n' "$HOME/key chains/first" "$HOME/second"
          echo saved >> "$HOME/events"
        else
          [[ "$4" == -s ]]
          shift 4
          if [[ $# == 3 ]]; then
            [[ "$1" == "$RUNNER_TEMP"/relay-sign.*/signing.keychain-db ]]
            echo added >> "$HOME/events"
            shift
          else
            [[ $# == 2 ]]
            echo restored >> "$HOME/events"
          fi
          [[ "$1" == "$HOME/key chains/first" && "$2" == "$HOME/second" ]]
        fi ;;
      create-keychain)
        [[ "$last" == "$RUNNER_TEMP"/relay-sign.*/signing.keychain-db ]]
        grep -Fxq saved "$HOME/events" ;;
      unlock-keychain|set-keychain-settings|set-key-partition-list)
        [[ "$last" == "$RUNNER_TEMP"/relay-sign.*/signing.keychain-db ]]
        grep -Fxq added "$HOME/events" ;;
      delete-keychain)
        [[ "$last" == "$RUNNER_TEMP"/relay-sign.*/signing.keychain-db ]]
        grep -Fxq restored "$HOME/events"
        echo deleted >> "$HOME/events" ;;
      find-certificate)
        [[ "$*" == "-a -Z -c Developer ID Certification Authority" ]]
        grep -Fxq added "$HOME/events"
        if [[ "${MODE:-}" == unavailable ]]; then exit 1; fi
        if [[ "${MODE:-}" == accepted ]]; then exit 44; fi
        if [[ "${MODE:-}" == preinstalled ]]; then
          echo "SHA-256 hash: $g2"
        else
          echo "SHA-256 hash: different"
        fi ;;
      import)
        if [[ "$2" == */DeveloperIDG2CA.cer ]]; then
          [[ $# == 4 && "$3" == -k && "$4" == "${2%/*}/signing.keychain-db" ]]
          echo intermediate >> "$HOME/events"
        else
          [[ "$2" == "$RUNNER_TEMP"/relay-sign.*/identity.p12 && "$5" == -k && "$6" == "${2%/*}/signing.keychain-db" ]]
        fi ;;
      find-identity)
        [[ "$last" == "$RUNNER_TEMP"/relay-sign.*/signing.keychain-db ]]
        grep -Fxq added "$HOME/events"
        if [[ "${MODE:-}" != preinstalled ]]; then grep -Fxq intermediate "$HOME/events"; fi
        printf '1) %040d "Developer ID Application: Test"\n' 1 ;;
      *) exit 40 ;;
    esac ;;
  curl)
    [[ "$last" == https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer ]]
    [[ "$*" == *" --proto =https "* ]]
    echo fetch >> "$HOME/events"
    echo fixture ;;
  shasum)
    if [[ "$last" == */DeveloperIDG2CA.cer ]]; then
      [[ "$1" == -a && "$2" == 256 && "$(cat "$last")" == fixture ]]
      if [[ "${MODE:-}" == wrong-digest ]]; then g2=invalid; fi
      printf '%s  %s\n' "$g2" "$last"
    else
      exec real-shasum "$@"
    fi ;;
  base64) cat >/dev/null; echo synthetic ;;
  codesign)
    service=com.staix.agent-kakao-relay
    if [[ "$last" == *agent-kakao-driver* ]]; then service="$service.driver"; fi
    case "$1" in
      --keychain)
        [[ "$*" == *" --options runtime --timestamp --identifier $service --sign "* ]]
        echo sign >> "$HOME/events" ;;
      --verify)
        [[ "$*" == *" --strict -R "* && "$*" == *"identifier \"$service\""* && "$*" == *'OU] = "TEAMSAMPLE"'* ]]
        if grep -q damaged "$last"; then exit 1; fi ;;
      -dv)
        echo "Identifier=$service"
        echo "TeamIdentifier=${TEAM:-TEAMSAMPLE}"
        echo 'CodeDirectory v=1 flags=0x10000(runtime)'
        echo 'Authority=Developer ID Application: Test'
        echo "Timestamp=${STAMP:-today}" ;;
      -d)
        if [[ "${MODE:-}" == mismatch && "$last" == */second/* ]]; then service=other; fi
        echo "designated => identifier \"$service\"" ;;
      *) exit 41 ;;
    esac ;;
  ditto)
    [[ -f "$4/agent-kakao-relay" && -f "$4/agent-kakao-driver" ]]
    [[ ! -e "$4/unrelated" ]] ;;
  xcrun)
    [[ "$*" == 'notarytool submit '* && "$*" == *' --wait --output-format json' ]]
    if [[ "${MODE:-}" == refused ]]; then echo '{"status":"Invalid"}'; exit 0; fi
    echo accepted >> "$HOME/events"
    echo '{"status":"Accepted"}' ;;
  spctl)
    grep -Fxq accepted "$HOME/events"
    [[ "$*" == '--assess --type install --verbose=4 '* ]]
    echo "assess $last" >> "$HOME/events"
    echo "source=${SOURCE:-Notarized Developer ID}" ;;
  launchctl|open)
    echo unexpected >> "$HOME/events"
    exit 42 ;;
  *) exit 42 ;;
esac
STUB
chmod +x "$mock/tool"
for cmd in cargo swift security curl shasum base64 codesign ditto xcrun spctl uname launchctl open; do ln -s tool "$mock/$cmd"; done
cd "$repo"
isolated() {
  env -i PATH="$mock" HOME="$root/home" TMPDIR="$root" RUNNER_TEMP="$root" \
    CI=true RUNNER_ENVIRONMENT=github-hosted RUNNER_OS=macOS GITHUB_ACTIONS=true GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REF_PROTECTED=true \
    GITHUB_REF=refs/tags/v0.3.0-rc.1 GITHUB_REF_NAME=v0.3.0-rc.1 GITHUB_SHA="$(printf '%040d' 1)" \
    APPLE_TEAM_ID=TEAMSAMPLE "$@"
}
sign_pair() {
  isolated APPLE_CERTIFICATE=mock APPLE_CERTIFICATE_PASSWORD=mock KEYCHAIN_PASSWORD=mock \
    APPLE_API_KEY='-----BEGIN PRIVATE KEY-----' APPLE_API_KEY_ID=mock APPLE_API_ISSUER_ID=mock \
    "$@" scripts/sign-macos-release.sh unsigned
}
refused() {
  if "$@" > "$root/log" 2>&1; then echo "Expected release refusal for $1" >&2; exit 1; fi
}
isolated scripts/build-candidate.sh unsigned
isolated scripts/build-candidate.sh comparison
cmp unsigned/service.sha256 comparison/service.sha256
echo excluded > unsigned/first/unrelated
refused isolated scripts/sign-macos-release.sh unsigned
refused sign_pair CI=false
refused sign_pair RUNNER_ENVIRONMENT=self-hosted
refused sign_pair RUNNER_OS=Linux
refused sign_pair GITHUB_EVENT_NAME=pull_request
refused sign_pair GITHUB_REF=refs/heads/main
refused sign_pair GITHUB_REF_PROTECTED=false
refused sign_pair APPLE_API_KEY=
[[ ! -e "$root/home/events" ]]
refused sign_pair MODE=bad-list
[[ ! -e "$root/home/events" ]]
refused sign_pair MODE=unavailable
grep -q 'G2' "$root/log"
[[ "$(cat "$root/home/events")" == "$(printf 'saved\nadded\nrestored\ndeleted')" ]]
: > "$root/home/events"
refused sign_pair MODE=wrong-digest
grep -q 'G2' "$root/log"
[[ "$(cat "$root/home/events")" == "$(printf 'saved\nadded\nfetch\nrestored\ndeleted')" ]]
: > "$root/home/events"
refused sign_pair MODE=mismatch
refused sign_pair STAMP=none
refused sign_pair TEAM=OTHER
refused sign_pair MODE=refused
if grep -Eq 'accepted|assess' "$root/home/events"; then exit 1; fi
[[ ! -e output ]]
: > "$root/home/events"
sign_pair MODE=preinstalled
if grep -Eq 'fetch|intermediate' "$root/home/events"; then exit 1; fi
grep -Fxq restored "$root/home/events"
: > "$root/home/events"
sign_pair MODE=accepted
[[ "$(grep -c '^sign$' "$root/home/events")" == 4 ]]
[[ "$(grep -v '^sign$' "$root/home/events")" == "$(printf 'saved\nadded\nfetch\nintermediate\naccepted\nrestored\ndeleted')" ]]
refused isolated SOURCE='Unnotarized Developer ID' deploy/build-bundle.sh unsigned output
[[ ! -e output ]]
: > "$root/home/events"
echo accepted >> "$root/home/events"
isolated deploy/build-bundle.sh unsigned output
[[ "$(grep -c '^assess .*/extracted/agent-kakao-relay-setup/bin/' "$root/home/events")" == 2 ]]
(cd output && shasum -a 256 -c SHA256SUMS)
jq -e '.version == "0.3.0-rc.1" and .driver.identifier == (.relay.identifier + ".driver") and
  .driver.sha256 != .relay.sha256 and (.service_sample_sha256 | length) == 64' output/candidate.json >/dev/null
tar -xzf output/*.tar.gz
bundle=agent-kakao-relay-setup
[[ ! -e "$bundle/sign.sh" && ! -e "$bundle/config.example.yaml" && ! -e "$bundle/helpers" ]]
echo '[broken](missing.md)' >> README.md
refused isolated deploy/build-bundle.sh unsigned failed-links
[[ ! -e failed-links ]]
driver="$bundle/bin/agent-kakao-driver-arm64"
echo damaged >> "$driver"
refused isolated "$bundle/setup.sh" <<< yes
[[ ! -e "$root/home/.agent-kakao-relay" ]]
cp unsigned/first/agent-kakao-driver "$driver"
refused isolated TEAM=OTHER "$bundle/setup.sh" <<< yes
isolated "$bundle/setup.sh" > "$root/log" <<< yes
for program in agent-kakao-relay agent-kakao-driver; do
  cmp "unsigned/first/$program" "$root/home/.agent-kakao-relay/bin/$program"
done
[[ "$(grep -c '^sign$' "$root/home/events")" == 0 ]]
# Upgrade from another verified pair without signing either program locally.
profile="$root/home/.agent-kakao-relay"
mkdir "$profile/state"
echo example > "$profile/config.yaml"
echo fixture > "$profile/state/dedupe.json"
echo sample > "$profile/ui.token"
echo '# next version' >> "$bundle/bin/agent-kakao-relay-arm64"
echo 'next version' >> "$driver"
isolated "$bundle/setup.sh" > "$root/log" <<< no
cmp unsigned/first/agent-kakao-relay "$profile/bin/agent-kakao-relay"
refused isolated TEAM=OTHER "$bundle/setup.sh" <<< yes
for program in agent-kakao-relay agent-kakao-driver; do
  cmp "unsigned/first/$program" "$profile/bin/$program"
done
isolated "$bundle/setup.sh" > "$root/log" <<< yes
grep -q Upgraded "$root/log"
for program in agent-kakao-relay agent-kakao-driver; do
  cmp "$bundle/bin/$program-arm64" "$profile/bin/$program"
done
(cd "$profile/bin" && shasum -a 256 agent-kakao-relay agent-kakao-driver | cmp - installed.sha256)
isolated "$bundle/setup.sh" > "$root/log" <<< yes
grep -q 'Already installed' "$root/log"
[[ "$(cat "$profile/config.yaml")" == example && "$(cat "$profile/state/dedupe.json")" == fixture ]]
[[ "$(cat "$profile/ui.token")" == sample && "$(grep -c '^sign$' "$root/home/events")" == 0 ]]
# A verified installation can repair just its command link, without
# reinstalling either program or running a local signing tool.
link="$root/home/.local/bin/akakao"
rm "$link"
cp "$root/home/events" "$root/before-link"
isolated "$bundle/setup.sh" > "$root/log" <<< no
[[ ! -L "$link" ]]
isolated "$bundle/setup.sh" > "$root/log" <<< yes
[[ "$(readlink "$link")" == "$profile/bin/agent-kakao-relay" ]]
cmp "$root/before-link" "$root/home/events"
rm "$link"
ln -s "$root/foreign" "$link"
refused isolated "$bundle/setup.sh" <<< yes
[[ "$(readlink "$link")" == "$root/foreign" ]]
rm "$link"

# Reinstall into a profile kept after removal. A bad bundle must still
# fail before publication. Verify the signed bytes on the successful run.
mv "$profile/bin" "$root/previous"
echo unrelated > "$profile/keep.dat"
refused isolated TEAM=OTHER "$bundle/setup.sh" <<< yes
[[ ! -e "$profile/bin" && ! -L "$link" ]]
before="$(grep -c '^assess ' "$root/home/events")"
isolated "$bundle/setup.sh" > "$root/log" <<< yes
[[ "$(grep -c '^assess ' "$root/home/events")" -eq $((before + 2)) ]]
for program in agent-kakao-relay agent-kakao-driver installed.sha256; do
  cmp "$root/previous/$program" "$profile/bin/$program"
done
[[ "$(readlink "$link")" == "$profile/bin/agent-kakao-relay" ]]
[[ "$(cat "$profile/config.yaml")" == example && "$(cat "$profile/state/dedupe.json")" == fixture ]]
[[ "$(cat "$profile/ui.token")" == sample && "$(cat "$profile/keep.dat")" == unrelated ]]
if grep -Eq '^(sign|unexpected)$' "$root/home/events"; then exit 1; fi
grep -q 'Developer ID' "$root/log"
if grep -q 'login keychain' "$root/log"; then exit 1; fi
echo "release: synthetic signing, archive, policy, setup, upgrade and recovery checks passed"
