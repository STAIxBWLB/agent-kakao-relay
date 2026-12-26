#!/usr/bin/env bash
# sign.sh <binary>: sign a maru-kakao-relay release binary with a stable,
# reusable self-signed code-signing identity (idempotent).
#
# Why the identity must stay the SAME across every build (never regenerate):
# macOS TCC keys the Accessibility/Automation grants a user makes in System
# Settings to the binary's code signature, not to its file contents. An
# ad-hoc signature's default designated requirement pins the exact code hash
# (cdhash), so every `cargo build --release`, even with no functional
# change, produces a signature TCC has never seen, and a person has to
# re-approve Accessibility (and answer a new Automation/System Events
# prompt) after every install. A signature made with a real certificate
# instead gets a designated requirement anchored to the *certificate*
# (issuer + leaf hash) plus `--identifier`, both of which are constant
# across rebuilds as long as every release is signed with this same
# "maru-kakao-relay" identity. Losing or rotating this identity throws away
# every prior grant, and each one must be approved by hand again. Treat the
# keychain item it creates as a durable asset of the Mac that runs the relay,
# not as build output.
#
# The identifier is part of that designated requirement, so each binary that
# needs its own TCC grant gets its own: the relay is com.maru.kakao-relay and
# maru-kakao-driver is com.maru.kakao-relay.driver. They share the identity (one
# keychain item, one certificate) and each keeps its own Accessibility grant
# across rebuilds.
#
# usage: sign.sh <path-to-binary> [bundle-identifier]
set -euo pipefail

BINARY="${1:?usage: sign.sh <path-to-binary> [bundle-identifier]}"
[[ -f "$BINARY" ]] || { echo "sign.sh: no such file: $BINARY" >&2; exit 1; }

IDENTITY_NAME="maru-kakao-relay"
BUNDLE_ID="${2:-com.maru.kakao-relay}"
LOGIN_KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

log()  { printf '\033[1;34m[sign]\033[0m %s\n' "$*"; }
die()  { printf '\033[1;31m[sign] FAIL:\033[0m %s\n' "$*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "macOS only"

# `-v` would hide the identity: a self-signed certificate is never trusted by the
# system evaluator, but codesign can still sign with it. Match by name without -v
# and resolve to the SHA-1 hash so a stray duplicate cannot make it ambiguous.
# All identities with our name, one SHA-1 per line.
identity_hashes() {
  security find-identity -p codesigning 2>/dev/null \
    | awk -v n="$IDENTITY_NAME" '$0 ~ "\"" n "\"" { print $2 }'
}
# The certificate hash the installed relay binary was signed with, if any.
installed_cert_hash() {
  local installed="$HOME/.maru-kakao-relay/bin/maru-kakao-relay"
  [[ -x "$installed" ]] || return 0
  codesign -d -r- "$installed" 2>/dev/null \
    | sed -n 's/.*certificate root = H"\([0-9a-fA-F]*\)".*/\1/p' | tr 'a-f' 'A-F' | head -1
}
# Resolve the identity to sign with. TCC keys the grant to the certificate,
# so with duplicates we must keep using the one the installed binary carries;
# a duplicate that matches nothing installed is an error, never a guess.
identity_hash() {
  local hashes count installed
  hashes="$(identity_hashes)"
  count="$(printf '%s\n' "$hashes" | grep -c . || true)"
  [[ "$count" -gt 0 ]] || return 0
  if [[ "$count" -eq 1 ]]; then printf '%s\n' "$hashes"; return 0; fi
  installed="$(installed_cert_hash)"
  if [[ -n "$installed" ]] && printf '%s\n' "$hashes" | grep -qx "$installed"; then
    printf '%s\n' "$installed"; return 0
  fi
  die "several '$IDENTITY_NAME' identities in the login keychain and none matches the installed binary; keep one and delete the rest: $(printf '%s ' $hashes | sed 's/ $//') (security delete-identity -Z <hash> ~/Library/Keychains/login.keychain-db)"
}
if [[ -n "$(identity_hash)" ]]; then
  log "identity '$IDENTITY_NAME' already in the login keychain; reusing it (this is the whole point)"
else
  log "no '$IDENTITY_NAME' codesigning identity found; creating one, one time only"

  WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/maru-kakao-relay-sign.XXXXXX")"
  chmod 700 "$WORKDIR"
  cleanup() {
    # Best-effort overwrite-then-unlink of the private key material. On SSDs
    # with wear leveling this is not a cryptographic erasure guarantee, only
    # standard hygiene: the key already lives in the keychain by this point.
    rm -P "$WORKDIR"/*.pem "$WORKDIR"/*.p12 2>/dev/null || true
    rm -rf "$WORKDIR"
  }
  trap cleanup EXIT

  openssl req -x509 -newkey rsa:2048 \
    -keyout "$WORKDIR/key.pem" -out "$WORKDIR/cert.pem" \
    -days 3650 -nodes \
    -subj "/CN=$IDENTITY_NAME/O=STAIxBWLB" \
    -addext "extendedKeyUsage=codeSigning" \
    -addext "keyUsage=digitalSignature"

  # macOS `security import` cannot read OpenSSL 3's default PKCS12 (AES +
  # SHA-256 MAC); the SHA-1/3DES encoding is the one it understands.
  openssl pkcs12 -export -macalg sha1 -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES \
    -inkey "$WORKDIR/key.pem" -in "$WORKDIR/cert.pem" \
    -out "$WORKDIR/id.p12" -passout pass:maru

  security import "$WORKDIR/id.p12" -k "$LOGIN_KEYCHAIN" -P maru -T /usr/bin/codesign

  # codesign needs an ACL entry to use the new key without a GUI prompt on
  # every invocation. This requires unlocking the login keychain once with
  # its password. We never write that password to disk or log it; set
  # LOGIN_KEYCHAIN_PASSWORD in the environment to skip the interactive
  # prompt (e.g. non-interactive provisioning), otherwise this reads it from
  # the terminal. macOS may additionally show a one-time "codesign wants to
  # use a key in your keychain" dialog the first time signing runs: click
  # Always Allow.
  if [[ -n "${LOGIN_KEYCHAIN_PASSWORD:-}" ]]; then
    KEYCHAIN_PASSWORD="$LOGIN_KEYCHAIN_PASSWORD"
  else
    read -rs -p "[sign] login keychain password (to authorize codesign's use of the new key, one time only): " KEYCHAIN_PASSWORD
    echo
  fi
  security set-key-partition-list -S apple-tool:,apple: -s -k "$KEYCHAIN_PASSWORD" "$LOGIN_KEYCHAIN"
  unset KEYCHAIN_PASSWORD LOGIN_KEYCHAIN_PASSWORD

  log "identity '$IDENTITY_NAME' created and trusted for codesign"
fi

log "signing $BINARY (identifier $BUNDLE_ID)"
IDENTITY_HASH="$(identity_hash)"
[[ -n "$IDENTITY_HASH" ]] || die "no '$IDENTITY_NAME' identity in the login keychain after creation"
codesign --force --options runtime --timestamp=none \
  --identifier "$BUNDLE_ID" --sign "$IDENTITY_HASH" "$BINARY"

VERIFY_OUT="$(codesign -dv --verbose=2 "$BINARY" 2>&1)"
echo "$VERIFY_OUT"
echo "$VERIFY_OUT" | grep -q "Authority=$IDENTITY_NAME" \
  || die "verification failed: 'Authority=$IDENTITY_NAME' not found in codesign output above"

log "designated requirement (this is what TCC keys the grant to):"
codesign -d -r- "$BINARY"

log "signed and verified: $BINARY"
