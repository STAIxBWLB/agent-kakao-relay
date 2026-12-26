#!/usr/bin/env bash
# Build the arm64 setup bundle from an existing release binary
# (`cargo build --release` first). Nothing is published from it: no release
# has been made yet.
#
# The bundle carries the service ID file used to gate setup and signing.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY="${1:-$ROOT_DIR/target/release/agent-kakao-relay}"
DIST_DIR="$ROOT_DIR/dist"
BUNDLE_DIR="$DIST_DIR/agent-kakao-relay-setup"
ARCH="$(uname -m)"

[[ "$ARCH" == "arm64" ]] || { echo "bundle build requires arm64 macOS" >&2; exit 1; }
[[ -x "$BINARY" ]] || { echo "release binary not found: $BINARY" >&2; exit 1; }

rm -rf "$BUNDLE_DIR"
mkdir -p "$BUNDLE_DIR/bin"
install -m 0755 "$BINARY" "$BUNDLE_DIR/bin/agent-kakao-relay-arm64"
install -m 0755 "$ROOT_DIR/deploy/setup.sh" "$BUNDLE_DIR/setup.sh"
install -m 0755 "$ROOT_DIR/deploy/sign.sh" "$BUNDLE_DIR/sign.sh"
install -m 0644 "$ROOT_DIR/deploy/service-id" "$BUNDLE_DIR/service-id"
for doc in README.md README.ko.md LICENSE THIRD_PARTY_NOTICES.md; do
  install -m 0644 "$ROOT_DIR/$doc" "$BUNDLE_DIR/$doc"
done
install -m 0644 "$ROOT_DIR/config.example.yaml" "$BUNDLE_DIR/config.example.yaml"

# agent-kakao-driver package sources: setup.sh builds them on the Mac that runs
# the relay, through the package's build.sh. Tests ship too: the package
# manifest declares the test target.
DRIVER_SRC="$ROOT_DIR/helpers/agent-kakao-driver"
DRIVER_DST="$BUNDLE_DIR/helpers/agent-kakao-driver"
mkdir -p "$DRIVER_DST"
install -m 0644 "$DRIVER_SRC/Package.swift" "$DRIVER_DST/Package.swift"
install -m 0755 "$DRIVER_SRC/build.sh" "$DRIVER_DST/build.sh"
cp -R "$DRIVER_SRC/Sources" "$DRIVER_SRC/Tests" "$DRIVER_DST/"

COPYFILE_DISABLE=1 tar -czf "$DIST_DIR/agent-kakao-relay-setup.tar.gz" \
  -C "$DIST_DIR" agent-kakao-relay-setup
shasum -a 256 "$DIST_DIR/agent-kakao-relay-setup.tar.gz"
