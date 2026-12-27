#!/usr/bin/env bash
# Only assess programs from an already notarized archive. An earlier spctl
# assessment can cache a refusal even after Apple accepts the submission.
set -euo pipefail
program="${1:?program required}"
identifier="${2:?identifier required}"
team="${3:?team required}"
fail() { echo "Release verification failed for $identifier. Download and check the original archive." >&2; exit 1; }
[[ "$team" =~ ^[A-Z0-9]{10}$ && "$identifier" =~ ^[a-zA-Z0-9.-]+$ ]] || fail
[[ -f "$program" && -x "$program" && ! -L "$program" ]] || fail
codesign --verify --strict -R "=identifier \"$identifier\" and anchor apple generic and certificate leaf[subject.OU] = \"$team\"" "$program" || fail
details="$(codesign -dv --verbose=4 "$program" 2>&1)" || fail
grep -Fxq "Identifier=$identifier" <<<"$details" || fail
grep -Fxq "TeamIdentifier=$team" <<<"$details" || fail
grep -q '^Authority=Developer ID Application:' <<<"$details" || fail
grep -Eq '^CodeDirectory .*flags=.*[(]runtime[)]' <<<"$details" || fail
grep -q '^Timestamp=.' <<<"$details" || fail
if grep -Eiq '^Timestamp=(none|not set)' <<<"$details"; then fail; fi
case "${4:-}" in
  --signature-only) ;; # Signing job only, before notarization.
  "")
    assessment="$(spctl --assess --type install --verbose=4 "$program" 2>&1)" || fail
    grep -Fxq 'source=Notarized Developer ID' <<<"$assessment" || fail ;;
  *) fail ;;
esac
requirement="$(codesign -d -r- "$program" 2>&1 | sed -n 's/^designated => //p')" || fail
[[ -n "$requirement" && "$requirement" != *$'\n'* ]] || fail
printf '%s\n' "$requirement"
