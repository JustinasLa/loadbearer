# loadbearer: working rules

- Commit as often as possible: small, focused commits.
- Small PRs, squash-merged as soon as they're green. Work on a feature branch,
  open a PR and always **squash merge** into `main`. The repo only allows
  squash merges.
- Before pushing: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- Never commit a `CLAUDE.md`. This file (`AGENTS.md`) is the only agent
  instructions file in the repo; `CLAUDE.md` is gitignored.
