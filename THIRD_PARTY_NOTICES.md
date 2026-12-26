# Third-party notices

This project is released under the MIT License (see [LICENSE](LICENSE)). The parts below come from other projects.

## Copied into this repository

| Part | Source | License |
| --- | --- | --- |
| `vendor/cli-output/` (output tokens and test fixtures) | https://github.com/STAIxBWLB/cli-output, v0.1.3 | MIT, Copyright (c) 2026 STAIx Inc., text in [vendor/cli-output/LICENSE](vendor/cli-output/LICENSE) |
| `tests/cli_fixtures.rs` | adapted from `rust/tests/fixtures.rs` in the same project, v0.1.7 | same |

`vendor/cli-output/SHA256SUMS` lists the checksums of the copied files. To verify them:

```bash
cd vendor/cli-output && shasum -a 256 -c SHA256SUMS
```

## Adapted ideas and rules

Some of the rules in `src/native.rs` that recognise times, senders and rooms, and the form of `chat_id`, follow the behaviour of [kmsg](https://github.com/channprj/kmsg), an unofficial KakaoTalk command line tool. Its source was read while these rules were written. kmsg is not included here and is not needed to run this project. Its license:

```text
MIT License

Copyright (c) 2026 Park Hee Chan

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Fetched at build time

Rust dependencies are not copied here. `Cargo.lock` pins them, `staix-cli-output` comes from a pinned git tag, and [deny.toml](deny.toml) lists the licenses that are accepted. The Swift driver uses only Apple frameworks and has no package dependencies.

A binary contains code from those crates. Nobody distributes a binary of this project yet; the notices for one belong to [#8](https://github.com/STAIxBWLB/agent-kakao-relay/issues/8).

KakaoTalk is a product of Kakao Corp. No part of it is included here.
