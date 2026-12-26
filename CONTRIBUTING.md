# Contributing

The project is in early development. Open an issue before a large change so that nobody does the work twice. The open plan is [#1](https://github.com/STAIxBWLB/agent-kakao-relay/issues/1).

## Never publish real data

This repository is public and Git keeps everything that is pushed. A value that a later commit removes is still published.

**Never put real KakaoTalk data into an issue, a pull request, a commit or a commit message.** That covers accessibility dumps, message files, logs, screenshots, room names, person names, organisation names, file names, tokens and home paths. Replace them with invented ones. If you pushed something by mistake, treat it as public: say so through a [private report](SECURITY.md) and do not point to it in public.

## Build and test

You need macOS 13 or later, a Rust toolchain with `rustfmt` and `clippy`, Swift 5.9 or later (Xcode or its command line tools) and Node.js. CI runs these commands on an Apple silicon runner with macOS 15:

```bash
node --test tests/room-state.test.cjs tests/dashboard.test.cjs
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets -- --test-threads=1
swift test --package-path helpers/maru-kakao-driver --jobs 2
```

None of them needs KakaoTalk. With the command line tools only, `swift test` may not find the testing plugin. Add its folder:

```bash
swift test --package-path helpers/maru-kakao-driver --jobs 2 \
  -Xswiftc -plugin-path \
  -Xswiftc "$(xcode-select -p)/usr/lib/swift/host/plugins/testing"
```

## Make an invented fixture

The message rules in `src/native.rs` are tested against files in `fixtures/native/`. The layout of a real dump matters. Its text does not, and must not be published.

1. Pause the relay (`maru-kakao-relay pause`) and wait until no cycle is running. The next commands bring KakaoTalk to the front and can mark the chat as read.
2. Save a dump **outside the repository**. Use a chat whose members would not object, best of all your own chat with yourself.

   ```bash
   maru-kakao-driver open "Room title"
   maru-kakao-driver read "Room title" --limit 30 > ~/private/dump.json
   maru-kakao-driver close "Room title"
   ```

3. Write a new file by hand, or edit a copy that also stays outside the repository until it is clean.
   - **Keep** every `frame`, the row and item order, the `role` of each item, and which fields are missing, empty or null.
   - **Keep the structure of labels**: the format of times and dates, a narrow no-break space (U+202F) before AM or PM, an unread count and its line break in front of a time, words of the KakaoTalk interface such as `Save` or `Edited`, and the size and expiry labels of a file.
   - **Invent** the chat title, every sender, every message, link and file name, and the description of every button and image that holds a name.
   - **Change** dates, times, sizes and counts too. Keep their format and order.
   - **Match** the script (Korean or Latin), the line count and the rough length of the text. A cut message keeps its 500 characters and the final `…`.
   - **Remove** `rows_sha256`. It is a hash of the real rows. A test that needs one uses an invented value.
   - Delete the rows that the case does not need.
4. Compare the results. The invented file must give the same count, sides, times and attachment counts as the real one.

   ```bash
   cargo run --example native_extract -- fixtures/native/my-case.json
   ```

5. Read the new file once more from top to bottom, then add a test that fails without your change.
6. Delete the real dump, and run `maru-kakao-relay resume`.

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
