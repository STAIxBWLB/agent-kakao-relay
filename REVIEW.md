# Review criteria

For anyone who reviews a pull request, person or tool.

## Look for

- **Bugs**: wrong behaviour, lost or duplicated messages, a missed failure path.
- **Contracts**: a refusal stays final, nothing presses or sends in KakaoTalk beyond what is documented, and the file formats in [README.md](README.md) and the rules in [docs/native-reader.md](docs/native-reader.md) still hold. A change to one of them changes the document in the same pull request.
- **Error messages**: each one names the cause and the next step.
- **Security**: input from the data folder and from KakaoTalk is untrusted. Check the token, paths and what gets logged.
- **Privacy**: no real room, person, organisation or file name, message text, home path or token in code, fixtures, tests, documents, commit messages or the pull request itself. A leak found in review blocks the merge. In public, say only that the check failed. Give the position in a [private report](SECURITY.md), and never repeat the value.

## Report

- Give each finding evidence (file and line, or a failing case), a severity, and whether the change introduced it or it was there before.
- **Important** means that it breaks behaviour, leaks data or breaches a rule above. The rest are nits. List at most five nits.
- Do not report what CI already enforces (formatting, clippy, dependency policy) or the contents of `vendor/`.
- A change to how messages are recognised needs a fixture that fails without it.
- A change to duplicate detection needs a test over several cycles, with a failed write and a retry in between.

## Release candidates

Keep the evidence for each exact commit and archive together. All boxes start open, including on a successful CI run. Do not post personal paths, identities, credential values or private scan results.

### Before choosing a release revision

An integration build may contain later experiments. Review the diff against the scope in [#1](https://github.com/STAIxBWLB/agent-kakao-relay/issues/1) before choosing a release commit. The default-off photo and skip settings do not authorize their inclusion or activation.

- [ ] Run the isolated tests on the exact commit. Check KST message IDs, local midnight, both daylight saving transitions and a daily retry after a rapid pause and resume. A room already skipped under the configured policy counts as decided for that daily run.
- [ ] Check the [offline migration rehearsal](docs/migration.md) with synthetic data. A repeated filename with a new expiry must be saved once. A repeated run must leave the same manifest and message IDs.
- [ ] Use a clean account to follow the [first-use guide](README.md#first-use-on-a-clean-mac). Record the OS, architecture, app version, interface language, launch context and grant states. Test cancellation, one consenting test room, a restart and removal. Verify that collected content remains. Keep test identities, paths and message data private.
- [ ] Confirm naming, redistribution and the private reporting route. Keep publication, production migration and any external delivery as separate decisions.

### Before signing

- [ ] Check repository protection in Settings. Require review and `ci-ok` on main, restrict creation, movement and deletion of `v*` tags to maintainers and require a human reviewer for the `release-signing` environment on these tags. Record any unavailable protections and stop if they cannot enforce this boundary. The workflow cannot configure repository protections.
- [ ] Review all visible history, issues, logs, artifacts and release metadata. Repeat [the private scan](CONTRIBUTING.md#check-for-private-values) on all visible history and the final commit. Resolve every finding privately. Keep the terms and raw reports off runners.
- [ ] Confirm the command `akakao`, service ID, Apple silicon archive format, expected Developer ID team and version with the owner. Match the package version and lockfile to the version tag. Use a reviewed commit on main and record its full SHA and review link.
- [ ] Set the repository variable `APPLE_TEAM_ID` and the repository secrets `APPLE_CERTIFICATE` (base64 PKCS#12), `APPLE_CERTIFICATE_PASSWORD`, `KEYCHAIN_PASSWORD`, `APPLE_API_KEY` (PEM or base64), `APPLE_API_KEY_ID`, and `APPLE_API_ISSUER_ID` only through the maintainer's credentials process. Limit access to trusted workflows and review changes to workflows and release scripts. A signing runner needs the Apple Developer ID Certification Authority G2 intermediate in its trusted search path. A temporary keychain alone may be insufficient. Stop on chain errors and have the maintainer check the signing environment.
- [ ] Manually run **Release candidate** with the protected prerelease tag (for example `v0.3.0-rc.1`), reviewed SHA and review confirmation. Tag creation alone starts no signing job. The candidate runs `scripts/check.sh` and the dependency audit without Apple credentials. Only the signing step receives the secrets. It uses a temporary keychain and never replaces the keychain search list. Do not run this script against personal credentials.

### Before publishing

- [ ] Save the run URL, passing Candidate checks and Candidate dependency audit, environment approval, and the verified artifact's `candidate.json` and `SHA256SUMS`. Compare the recorded commit, version, team, both identifiers, SHA-256 values and designated requirements. Two fresh builds must agree on the requirements. The service hash uses the installer rendering with the temporary home replaced by `/opt/relay-sample/home`.
- [ ] Confirm the notarization was accepted before any Gatekeeper assessment. Verify both extracted programs with `codesign --verify --strict` and `spctl --assess --type install --verbose=4`. Require `source=Notarized Developer ID`. Check the downloaded artifact with `shasum -a 256 -c SHA256SUMS` and compare the archive digest with the reviewed workflow summary.
- [ ] On a second Apple silicon Mac with no development tools, use that exact archive and confirm both installed digests, initial setup and removal. Record the macOS version and results. A person at that Mac must approve Accessibility and Automation again when moving from a self-signed build. Keep real chats and live cutover outside this rehearsal.
- [ ] For the final tag repeat the private check, human review, workflow and second-Mac verification against the final commit and final bytes. Obtain the owner's explicit choice of whether other projects may package the driver or must reference an installed copy. Check that the choice appears in the draft notes. A prerelease only supplies an artifact. A final tag run creates a draft.
- [ ] Compare every draft asset to the verified artifact. Obtain a separate human decision to publish v0.3.0. No workflow publishes it.
