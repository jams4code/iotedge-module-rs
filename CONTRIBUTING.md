# Contributing

Thanks for helping. Bug reports, interop results from real gateways and pull requests are all welcome.

## Before you start

For anything larger than a small fix, open an issue first and describe the change. The client makes promises about delivery and memory (see [docs/design.md](docs/design.md)); a change that touches them needs agreement on the new behaviour before code.

## Building and testing

Rust stable. No Azure account, IoT Edge runtime or network access is needed: the tests run against a fake edgeHub and a fake workload API in `crates/iotedge-module/src/testkit.rs`.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo doc --workspace --no-deps
```

CI also runs the tests on arm64, checks that the workspace builds on Rust 1.85, the oldest supported version, and runs [`cargo deny`](https://github.com/EmbarkStudios/cargo-deny) with `deny.toml`.

## What a good pull request has

- **A test for the behaviour**, written against the public API in `src/e2e.rs` when it is visible to applications, or next to the code when it is internal. Tests must not depend on timing luck: wait on events from the fakes, not on sleeps.
- **The design document updated** when the change affects the protocol mapping, delivery semantics, limits or the capability table.
- **No new dependency without a reason** in the description. Every dependency is compiled into every module on every gateway. Native code beyond `ring` will not be accepted.
- **No `unsafe`.** The crate forbids it.
- **Docs on every public item**, written for the person calling it: what it does, when it fails, what it costs.
- **An entry in [CHANGELOG.md](CHANGELOG.md)** under Unreleased for anything a user can notice.

## Interop reports

Results from real hardware are valuable. If you ran the reference module or your own on a gateway, open an issue with the IoT Edge version, architecture, what you ran and what you saw. [docs/interop.md](docs/interop.md) and [docs/benchmark.md](docs/benchmark.md) describe the procedures used here.

## Licence

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed under the MIT and Apache-2.0 licences, without any additional terms or conditions.
