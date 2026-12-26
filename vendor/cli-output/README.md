# CLI output standard v1

The tokens, fixtures and license come from [cli-output v0.1.3](https://github.com/STAIxBWLB/cli-output/tree/v0.1.3), commit `310daae9b23838a56c09be3f5a53ba2527870ab6`. From this directory, verify with `shasum -a 256 -c SHA256SUMS`.

The Rust implementation and fixture runner were introduced later. The relay pins the shared Rust crate at v0.1.7 and adapts its MIT-licensed fixture runner in `tests/cli_fixtures.rs`. The v1 tokens are byte-identical across both tags. Run `cargo test --test cli_fixtures` to check compatibility with the vendored cases.
