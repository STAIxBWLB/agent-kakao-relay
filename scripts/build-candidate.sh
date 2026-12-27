#!/usr/bin/env bash
# Two independent release builds. This job has no signing inputs.
set -euo pipefail
[[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || exit 1
out="${1:?new output directory required}"
mkdir "$out"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
work="$(cd "$work" && pwd -P)"
for build in first second; do
  mkdir "$out/$build"
  cargo build --locked --release --jobs 2 --target-dir "$work/$build/rust"
  cp "$work/$build/rust/release/agent-kakao-relay" "$out/$build/"
  swift_args=(--package-path helpers/agent-kakao-driver --scratch-path "$work/$build/swift" --jobs 2 -c release)
  swift build "${swift_args[@]}" --product agent-kakao-driver
  swift_bin="$(swift build "${swift_args[@]}" --show-bin-path)"
  cp "$swift_bin/agent-kakao-driver" "$out/$build/"
done
python3 -I scripts/release_notices.py --output "$out/DEPENDENCY_LICENSES.txt"

# Render the actual installer output into an empty synthetic profile. Nothing
# is loaded into launchd. Check paths, replace the temporary prefix, hash only.
home="$work/sample"
bin="$home/.agent-kakao-relay/bin"
mkdir -p "$bin"
cp "$out/first/agent-kakao-relay" "$bin/"
HOME="$home" AGENT_KAKAO_RELAY_NO_LAUNCHD=1 "$bin/agent-kakao-relay" install >/dev/null
python3 -I - "$home" "$(cat deploy/service-id)" > "$out/service.sha256" <<'PY'
import hashlib, pathlib, plistlib, sys
home, label = sys.argv[1:]
raw = (pathlib.Path(home) / "Library" / "LaunchAgents" / (label + ".plist")).read_bytes()
plist = plistlib.loads(raw)
if (plist["Label"] != label or
    plist["ProgramArguments"] != [home + "/.agent-kakao-relay/bin/agent-kakao-relay"] or
    not all(plist[key].startswith(home + "/.agent-kakao-relay/state/")
            for key in ("StandardOutPath", "StandardErrorPath"))):
    sys.exit("Unexpected service definition. Review the sample rendering.")
print(hashlib.sha256(raw.replace(home.encode(), b"/opt/relay-sample/home")).hexdigest())
PY
