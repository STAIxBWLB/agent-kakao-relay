# Security policy

This project is in early development. Fixes go to the current `main` branch and the next release. 0.3.0 is the first release. Release candidates get no fixes.

## Report a problem

Open [Report a vulnerability](https://github.com/STAIxBWLB/agent-kakao-relay/security/advisories/new) in GitHub's **Security** tab. Sign in to GitHub if the form is unavailable. Keep vulnerability details out of public issues and pull requests.

Say what you did, what happened, what an attacker gains, and which version or commit you used.

**Never attach real KakaoTalk data**, in a private report either: no accessibility dumps, message files, logs, screenshots, room names, person names, filenames, account details, paths, tokens or recovery markers. Rebuild the case with invented names and text. [CONTRIBUTING.md](CONTRIBUTING.md) explains how.

## What counts

Examples of problems worth reporting:

- a message sent to a room other than the requested one, or sent without `send_allowed`
- a button pressed in KakaoTalk that the design does not allow
- message text, names or tokens written to a place that this project does not document
- a way for another web page, user or device to use the local controls

## Known limits

These are known and tracked. A new way to exploit them is still worth a private report.

- The static page is public. All API routes require a token. Processes that can read the private profile can act as the user. Keep the profile and credentials out of synced folders and reports.
- The UI binds only to loopback and uses plain HTTP. Do not forward it to a network. A mutation must supply the matching Origin as well as a valid token and Host.
- Collected messages are plain files. Anyone who can read the data folder, or a synced copy of it, can read the messages.
- Whoever can write to `outbox/pending/` in the data folder can ask the relay to send, when `send.enabled` is true, to enabled rooms that have `send_allowed: true`.
- The Accessibility permission lets the relay and the driver control other apps on the Mac. Grant it only to binaries that you built or trust.

## Private reporting check

On 2026-12-27 the repository's read-only GitHub private vulnerability reporting setting returned `enabled: true`. This confirms the setting only. Receipt by a maintainer remains unverified.

Before publication, arrange a private check with a maintainer. With their approval, have a signed-in non-maintainer open the link above and submit a clearly labeled synthetic test through the private form. Have the maintainer confirm private receipt and the reporter confirm the reply. Close the test privately. If any step fails, keep publication on hold and repair the private route. Never fall back to a public issue.
