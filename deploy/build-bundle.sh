#!/usr/bin/env bash
# Package one accepted pair, then verify the copies extracted from the archive.
# Run from the repository root in a clean checkout without signing credentials.
set -euo pipefail
fail() { echo "Cannot package candidate. $1." >&2; exit 1; }
root="${1:?candidate builds required}"
out="${2:?new output directory required}"
team="${APPLE_TEAM_ID:?release team required}"
tag="${GITHUB_REF_NAME:?release tag required}"
commit="${GITHUB_SHA:?release commit required}"
[[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || fail "Use an Apple silicon macOS runner"
[[ "$team" =~ ^[A-Z0-9]{10}$ && "$commit" =~ ^[a-f0-9]{40}$ ]] || fail "Invalid team or commit. Check the team ID and reviewed SHA"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?$ ]] || fail "Invalid release tag. Select a version tag"
service="$(cat deploy/service-id)"
service_hash="$(cat "$root/service.sha256")"
[[ "$service_hash" =~ ^[a-f0-9]{64}$ && -s "$root/DEPENDENCY_LICENSES.txt" ]] || fail "Rebuild the service hash and dependency notices"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
name=agent-kakao-relay-setup
bundle="$work/$name"
archive="$name-$tag-arm64.tar.gz"
mkdir -p "$bundle/bin" "$bundle/docs" "$bundle/deploy" "$bundle/vendor/cli-output"
install -m 0755 deploy/setup.sh deploy/verify-release.sh "$bundle/"
install -m 0644 deploy/service-id "$bundle/"
install -m 0644 deploy/service-id "$bundle/deploy/"
printf '%s\n' "$team" > "$bundle/team-id"
install -m 0644 README.md README.ko.md LICENSE THIRD_PARTY_NOTICES.md SECURITY.md \
  CONTRIBUTING.md CHANGELOG.md REVIEW.md Cargo.lock "$root/DEPENDENCY_LICENSES.txt" "$bundle/"
install -m 0644 docs/native-reader.md docs/migration.md "$bundle/docs/"
install -m 0644 vendor/cli-output/LICENSE "$bundle/vendor/cli-output/"
for program in agent-kakao-relay agent-kakao-driver; do
  install -m 0755 "$root/first/$program" "$bundle/bin/$program-arm64"
done
COPYFILE_DISABLE=1 tar -czf "$work/$archive" -C "$work" "$name"
mkdir "$work/extracted"
tar -xzf "$work/$archive" -C "$work/extracted"
bundle="$work/extracted/$name"
python3 -I scripts/bundle_links.py "$bundle"
sha() { shasum -a 256 "$1" | awk '{print $1}'; }
for program in agent-kakao-relay agent-kakao-driver; do
  identifier="$service"
  if [[ "$program" == agent-kakao-driver ]]; then identifier="$service.driver"; fi
  binary="$bundle/bin/$program-arm64"
  cmp "$root/first/$program" "$binary"
  requirement="$(deploy/verify-release.sh "$binary" "$identifier" "$team")"
  digest="$(sha "$binary")"
  [[ "$digest" =~ ^[a-f0-9]{64}$ ]] || fail "Cannot verify the program digest. Check the extracted bundle"
  jq -n --arg identifier "$identifier" --arg requirement "$requirement" --arg sha256 "$digest" \
    '{identifier:$identifier,designated_requirement:$requirement,sha256:$sha256}' > "$work/$program.json"
done
archive_hash="$(sha "$work/$archive")"
[[ "$archive_hash" =~ ^[a-f0-9]{64}$ ]] || fail "Cannot verify the archive digest. Rebuild the bundle"
jq -n --arg commit "$commit" --arg version "${tag#v}" --arg team "$team" \
  --arg service "$service_hash" --arg archive "$archive_hash" \
  --slurpfile relay "$work/agent-kakao-relay.json" --slurpfile driver "$work/agent-kakao-driver.json" \
  '{commit:$commit,version:$version,team:$team,archive_sha256:$archive,
    service_sample_sha256:$service,relay:$relay[0],driver:$driver[0],
    archive_checks:["codesign --verify --strict","source=Notarized Developer ID","README links"]}' \
    > "$work/candidate.json"
(cd "$work" && shasum -a 256 "$archive" candidate.json > SHA256SUMS)
mkdir "$out"
mv "$work/$archive" "$work/candidate.json" "$work/SHA256SUMS" "$out/"
