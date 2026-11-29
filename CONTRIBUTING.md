# Contributing

- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit messages and PR titles: `type(scope): summary` (scope optional).
- Write PR descriptions as concise bullet points only. Summarize what changed and what you verified; call out anything important you couldn't check.
- Keep changes focused and add or update tests when behavior changes.
- Before opening a PR, run `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features -- -W clippy::pedantic -D warnings`, and `cargo test`. For webhook changes, also run the [Harbor E2E test](docs/webhooks.md#testing).
