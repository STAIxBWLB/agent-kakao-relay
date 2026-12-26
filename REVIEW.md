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
