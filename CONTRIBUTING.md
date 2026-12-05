# Contributing

Install Rust 1.96 or later with rustfmt and Clippy. SQLite builds from bundled
sources, so use a host C compiler such as MSVC Build Tools on Windows or GCC on
Linux. Phase 0 tests run with the fake driver and require no KVM host.

Run these checks from the repository root before opening a pull request:

~~~sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
~~~

Follow the [release reliability checklist](docs/reliability/README.md) before publishing a tag's draft release.

Use LF line endings. If you change a wire type, operation, or workload profile,
regenerate the relevant checked-in file as described in
[the contract versioning rules](contracts/README.md). Commits should describe a
focused change. Explain behavior changes and verification in the pull request.
