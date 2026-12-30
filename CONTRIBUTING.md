# Contributing

The project is in early development. Open an issue before a large change so that nobody does the work twice. The open plan is [#1](https://github.com/STAIxBWLB/agent-kakao-relay/issues/1).

## Never publish real data

This repository is public and Git keeps everything that is pushed. A value that a later commit removes is still published.

**Never put real KakaoTalk data into an issue, a pull request, a commit or a commit message.** That covers accessibility dumps, message files, logs, screenshots, room names, person names, organisation names, file names, tokens and home paths. Replace them with invented ones. If you pushed something by mistake, treat it as public: say so through a [private report](SECURITY.md) and do not point to it in public.

For a bug report, include the commit, macOS version, interface language and a minimal invented reproduction. Keep credentials and recovery files out of public and private reports. For vulnerabilities, follow [SECURITY.md](SECURITY.md).

## Build and test

You need macOS 13 or later, a Rust toolchain with `rustfmt` and `clippy`, Swift 5.9 or later (Xcode or its command line tools), Python 3, jq and Node.js. Run the same credential-free checks as CI from a source checkout.

```bash
bash scripts/check.sh
```

The `--policy` subset checks privacy detection and exercises installation, signing and notarization with mock commands. The `--code` subset runs UI state tests, formatting, Clippy, Rust tests and driver tests on macOS 15 in CI. The Rust test script runs all Cargo targets with one test thread, a temporary home and a separate build directory. It fails if any test invokes the recording driver in the relay's install directory or on PATH. Tests that need a driver supply their own fake.

The required check is `ci-ok`. A [release candidate](REVIEW.md#release-candidates) additionally requires the locked dependency audit, private review, verified signatures and a separate installation rehearsal.

None of these checks needs KakaoTalk. With the command line tools only, `swift test` may not find the testing plugin. Add its folder:

```bash
swift test --package-path helpers/agent-kakao-driver --jobs 2 \
  -Xswiftc -plugin-path \
  -Xswiftc "$(xcode-select -p)/usr/lib/swift/host/plugins/testing"
```

## Make an invented fixture

Start with a synthetic JSON file in [fixtures/native](fixtures/native/) or create a small one by hand. The parser runs without KakaoTalk. Never import or edit a real dump for a report.

1. Keep only the rows that demonstrate the problem. Preserve the frame layout, order, roles and distinctions between empty, missing and null fields.
2. Invent all titles, senders, message bodies, links, file names, button labels, image descriptions, dates, counts and paths. Match the language, label formats and line breaks you need. Omit `rows_sha256` unless the test generates it from synthetic rows.
3. Run the parser offline, for example with the existing fixture below.

   ```bash
   cargo run --example native_extract -- fixtures/native/one-to-one-en.json
   ```

4. Check the extracted count, sender side, time and attachments. Add an assertion for the behavior you need. Review every field before sharing even a private report.

## Check for private values

`scripts/privacy_check.py` looks for values from a list that only you have. Keep the list **outside the repository**:

```json
{
  "strong": {"room": ["Invented Room Title"], "person": ["Invented Name"]},
  "weak": {"word": ["club"]}
}
```

- `strong` values must never appear. One match exits with status 1. A list without any strong value is refused.
  The check looks for literal matches even inside longer names and numbers. It ignores a shorter fragment of a valid standalone `YYYY-MM-DD` date, including the date in an ISO timestamp. A listed whole date, an invalid date or a date joined to a name still triggers the check.
- `weak` values are short or common words. Matches are listed for you to look at and do not fail the check.

The output holds counts and positions, never the matched value.

```bash
# every commit of your branch: message, author, paths and contents
python3 -I scripts/privacy_check.py --terms ~/private/terms.json --rev main..HEAD

# the tracked and unignored files on disk, before you commit
python3 -I scripts/privacy_check.py --terms ~/private/terms.json --worktree

# the check itself; this is all that CI runs
python3 -I scripts/privacy_check.py --self-test
```

Put into the list the names of your rooms and the people in them, your account names and your home path. The check finds only what is in the list, so it does not replace reading your diff. CI has no list and cannot find a leak for you.

## Pull requests

- Keep one purpose per pull request, and write commit messages in the `type: summary` form (`fix: ...`, `feat: ...`, `docs: ...`).
- Change `README.md` and `README.ko.md` together.
- [REVIEW.md](REVIEW.md) lists what reviewers look for.
- Contributions are accepted under the [MIT License](LICENSE).

## Before publishing a build

Run the source checks and prepare the license file in a new staging directory after building with the locked dependencies.

```bash
bash tests/driver-isolation.sh publication_
stage=$(mktemp -d)
python3 -I scripts/release_notices.py --output "$stage/DEPENDENCY_LICENSES.txt"
```

The tests compare documented defaults in both languages, reporting links, issue templates, vendored file hashes and the source inventory. The offline script collects the license and notice files from the locked Apple silicon dependency graph, including build dependencies. It rejects missing or unlisted declarations and checks additional required files for dependencies with multiple notices.

A maintainer still needs to record the following decisions against the candidate before publication.

- Inspect the actual executables, resources and linked libraries against [the inventory](THIRD_PARTY_NOTICES.md). Check redistribution rights, attribution and any modified files. Include the generated text, both project and vendored licenses, the inventory and the lockfile. Review new third-party code and artwork separately.
- Check the product name, identifier, setup notice and screenshots in both languages. Use an independent project name, plain text references to the official app and no vendor artwork. Keep the affiliation disclaimer, account risk and uncertainty about personal archiving visible. On 2026-12-30 the owner decided to keep the current names and to publish 0.3.0 without a legal opinion or an answer from Kakao. The README lists what [the policies](README.md#what-the-policies-say) leave open. Hold publication if a new naming or rights question comes up.
- Complete the [private reporting check](SECURITY.md#private-reporting-check) and record only the result and date. Keep reports and identifying details private.

For changes to message IDs, state or send recovery, run the [synthetic migration and rollback rehearsal](docs/migration.md) before considering a handoff.
