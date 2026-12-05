# loadbearer: working rules

- Commit as often as possible: small, focused commits.
- Work on a feature branch, open a PR, and always **squash merge** into `main`.
  The repo only allows squash merges.
- Before pushing: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
