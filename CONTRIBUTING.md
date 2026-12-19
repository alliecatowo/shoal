# Contributing to shoal

Thanks for your interest — this is a passion project, so please be patient. Issues, pull requests
and questions are all welcome. Small, focused pull requests with a clear description are the easiest
to review.

## Before you start

- Search [existing issues](https://github.com/alliecatowo/shoal/issues) and the
  [status and limits](https://alliecatowo.github.io/shoal/docs/status-limits/) page first.
- For anything larger than a bug fix, open an issue to discuss the approach before writing code.
- Security problems go through [SECURITY.md](SECURITY.md), not public issues.
- By participating you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

## Development setup

You need the Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it automatically) on
Linux or macOS. [mise](https://mise.jdx.dev/) is optional but provides the task shortcuts below.

CI drives its gates through shoal itself, so build the debug binary first:

```sh
git clone https://github.com/alliecatowo/shoal.git
cd shoal
cargo build -p shoal-sh --locked
target/debug/shoal scripts/ci-lint.shl   # cargo fmt --check, source audit, clippy -D warnings
target/debug/shoal scripts/ci-test.shl   # workspace build, help audit, tests, CLI conformance
```

`mise run check` runs the broader local check script. Fuzz targets live in `fuzz/`.

## Making a change

1. Fork the repository and branch from `main`.
2. Keep the change focused; unrelated clean-ups belong in a separate PR.
3. Add or update tests for behaviour you change, and update `man/`, `site/` or `spec/` when
   user-facing behaviour changes.
4. Run the lint and test gates above. CI runs them on Linux and macOS and they must pass before merge.
5. Open a pull request and fill in the template.

## Licence

shoal is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion is
dual-licensed as above, without any additional terms or conditions.
