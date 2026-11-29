# Contributing

- Use [Conventional Commits](https://www.conventionalcommits.org/) for commit
  messages and PR titles: `type(scope): summary` (scope optional).
- Write PR descriptions as concise bullet points only. Summarize what changed
  and what you verified, and note any important checks you couldn't run.
- Wrap Markdown prose at 80 characters. Leave tables, links, and code unbroken
  when wrapping would hurt readability or change behavior.
- Keep changes focused and add or update tests when behavior changes.
- Before opening a PR, run the checks below. For webhook changes, also run the
  [Harbor E2E test](docs/webhooks.md#testing).

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- \
  -W clippy::pedantic -D warnings
cargo test
```
