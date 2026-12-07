# Contributing to Jarvis Cloud

Thanks for your interest. Bug reports, fixes and focused improvements are welcome. Report security problems privately as described in [SECURITY.md](SECURITY.md), never in a public issue.

## Setup

1. Install Rust with [rustup](https://rustup.rs). The crate uses edition 2024 and needs Rust 1.92 or newer. CI uses the latest stable release.
2. Clone the repository and run the tests:

   ```sh
   cargo test --locked
   ```

3. Run the service locally with open registration:

   ```sh
   JARVIS_REGISTRATION=open cargo run
   ```

   It listens on `127.0.0.1:8080` and creates `jarvis.sqlite3` in the working directory. The [configuration table](README.md#configuration) lists every environment variable.

Docker is needed only when you change the `Dockerfile` or `compose.netbird.yml`.

## Checks

Run these before you open a pull request. CI runs the same commands and also builds the Docker image:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Pull requests

- Keep each pull request to one change, and explain what it changes and why.
- Add or update tests for every change in behavior. HTTP API behavior belongs in `tests/api.rs`, tool gateway behavior in `tests/tools.rs`.
- Update the README when you change an endpoint, an environment variable, the security model or the deployment.
- Do not change the key derivation, the vault format or the login proof without a migration plan. Existing clients and accounts depend on them byte for byte.
- Keep real names, email addresses, hostnames, IP addresses and tokens out of code, tests and fixtures. Use `example.com` or `example.test`, documentation or CGNAT addresses such as `100.90.0.12`, and obviously fake tokens.
- Commit `Cargo.lock` changes together with the `Cargo.toml` change that causes them.

By contributing, you agree that your contributions are dual licensed under the MIT license and the Apache License 2.0, as described in the [README](README.md#license).
