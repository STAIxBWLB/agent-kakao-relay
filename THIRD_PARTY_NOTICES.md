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

## Rust dependency inventory

This inventory lists all 105 external packages in [Cargo.lock](Cargo.lock), including target-specific dependencies. Each entry is a package name and version from `cargo metadata --locked --offline --format-version 1`. The following review uses [deny.toml](deny.toml).

| Declared license expression | Packages |
| --- | --- |
| `(MIT OR Apache-2.0) AND Unicode-3.0` (1) | `unicode-ident@1.0.24` |
| `Apache-2.0` (1) | `sync_wrapper@1.0.2` |
| `Apache-2.0 OR BSL-1.0` (1) | `ryu@1.0.23` |
| `Apache-2.0 OR MIT` (6) | `atomic-waker@1.1.2`, `autocfg@1.5.1`, `equivalent@1.0.2`, `fastrand@2.5.0`, `indexmap@2.14.0`, `pin-project-lite@0.2.19` |
| `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` (3) | `linux-raw-sys@0.12.1`, `rustix@1.1.7`, `wasi@0.11.1+wasi-snapshot-preview1` |
| `MIT` (20) | `axum-core@0.5.6`, `axum@0.8.9`, `bytes@1.12.1`, `generic-array@0.14.7`, `http-body-util@0.1.4`, `http-body@1.1.0`, `hyper-util@0.1.20`, `hyper@1.11.0`, `mio@1.2.2`, `slab@0.4.12`, `staix-cli-output@0.1.7`, `tokio-macros@2.7.2`, `tokio@1.54.2`, `tower-layer@0.3.3`, `tower-service@0.3.3`, `tower@0.5.3`, `tracing-core@0.1.36`, `tracing@0.1.44`, `unsafe-libyaml@0.2.11`, `zmij@1.0.23` |
| `MIT AND BSD-3-Clause` (1) | `matchit@0.8.4` |
| `MIT OR Apache-2.0` (65) | `bitflags@2.13.1`, `block-buffer@0.10.4`, `bumpalo@3.20.3`, `cc@1.4.0`, `cfg-if@1.0.4`, `chrono@0.4.45`, `core-foundation-sys@0.8.7`, `cpufeatures@0.2.17`, `crypto-common@0.1.7`, `digest@0.10.7`, `errno@0.3.14`, `find-msvc-tools@0.1.9`, `form_urlencoded@1.2.2`, `futures-channel@0.3.33`, `futures-core@0.3.33`, `futures-task@0.3.33`, `futures-util@0.3.33`, `getrandom@0.4.3`, `hashbrown@0.17.1`, `http@1.5.0`, `httparse@1.10.1`, `httpdate@1.0.3`, `iana-time-zone-haiku@0.1.2`, `iana-time-zone@0.1.65`, `itoa@1.0.18`, `js-sys@0.3.103`, `libc@0.2.192`, `log@0.4.33`, `mime@0.3.17`, `num-traits@0.2.19`, `once_cell@1.21.4`, `percent-encoding@2.3.2`, `proc-macro2@1.0.107`, `quote@1.0.47`, `rustversion@1.0.23`, `serde@1.0.230`, `serde_core@1.0.230`, `serde_derive@1.0.230`, `serde_json@1.0.157`, `serde_path_to_error@0.1.20`, `serde_yaml@0.9.34+deprecated`, `sha2@0.10.9`, `shlex@2.0.1`, `signal-hook-registry@1.4.8`, `smallvec@1.15.2`, `socket2@0.6.5`, `syn@2.0.119`, `syn@3.0.3`, `tempfile@3.27.0`, `terminal_size@0.4.4`, `thiserror-impl@2.0.19`, `thiserror@2.0.19`, `typenum@1.20.1`, `unicode-normalization@0.1.25`, `wasm-bindgen-macro-support@0.2.126`, `wasm-bindgen-macro@0.2.126`, `wasm-bindgen-shared@0.2.126`, `wasm-bindgen@0.2.126`, `windows-core@0.62.2`, `windows-implement@0.60.2`, `windows-interface@0.59.3`, `windows-link@0.2.1`, `windows-result@0.4.1`, `windows-strings@0.5.1`, `windows-sys@0.61.2` |
| `MIT OR Apache-2.0 OR LGPL-2.1-or-later` (1) | `r-efi@6.0.0` |
| `MIT OR Apache-2.0 OR Zlib` (1) | `tinyvec_macros@0.1.1` |
| `MIT/Apache-2.0` (3) | `android_system_properties@0.1.5`, `serde_urlencoded@0.7.1`, `version_check@0.9.5` |
| `Unlicense OR MIT` (1) | `memchr@2.8.3` |
| `Zlib OR Apache-2.0 OR MIT` (1) | `tinyvec@1.12.0` |

- The [MIT](https://opensource.org/license/mit) option is available where listed, including the older `MIT/Apache-2.0` spelling. Preserve the copyright and permission notices. For `r-efi`, the MIT grant is in [AUTHORS](https://github.com/r-efi/r-efi/blob/7e1b0322d31d625f81a5656096330934f9cd835d/AUTHORS). The [pinned CLI library license](https://github.com/STAIxBWLB/cli-output/blob/ba9712592e354dd4226af94e2a5d38b612f1755c/LICENSE) matches the vendored MIT text byte for byte.
- For `matchit`, retain both `LICENSE` and `LICENSE.httprouter` (MIT and [BSD-3-Clause](https://opensource.org/license/bsd-3-clause)). For `unicode-ident`, retain [`LICENSE-UNICODE`](https://www.unicode.org/license.txt) alongside `LICENSE-MIT`.
- Use [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0) for `sync_wrapper` and `ryu`. Include the license, retain applicable notices and identify modified files when redistributing changes.

The Swift package uses system frameworks and declares no external package dependencies. No KakaoTalk code or artwork is bundled.

## Binary distribution

Before distributing binaries, [#8](https://github.com/STAIxBWLB/agent-kakao-relay/issues/8) must check the actual linked and packaged files and include the corresponding license texts, copyright notices and applicable NOTICE files. This inventory describes the source pins. A package listed here may be absent from the macOS binary.
