# loadbearer: notes for agents

## Using lb

`lb` runs shell commands over SSH on the user's machines (contabo, pc, laptop), split by free CPU. Run `lb guide` for the cheat sheet: recipes, flags, exit codes and JSON shapes. `lb doctor` says what's wrong and how to fix it.

## Developing lb

Layout:
- `src/config.rs` TOML config · `src/probe.rs` probe scripts and parser · `src/scheduler.rs` pure placement logic.
- `src/script.rs` worker/cancel bash scripts, job lines and markers · `src/worker.rs` one worker session (a shell that stays open) · `src/transport.rs` ssh/local execution and control masters.
- `src/daemon.rs` probe loop, dispatcher, worker pool, retries, persistence · `src/server.rs` axum API · `src/client.rs` HTTP client.
- `src/cli.rs` the `lb` CLI · `src/doctor.rs` `lb doctor` · `src/agents.rs` `lb setup-agents` (targets table).
- `src/colab.rs` `lb colab` (keys, tunnel permission, secret, notebook) · `src/colab_runtime.py` the notebook cell that runs on Colab. `docs/COLAB.md` is the user guide.
- `docs/AGENT_GUIDE.md` is compiled into `lb guide`; `agent/skills/loadbearer/SKILL.md` and `agent/instructions-block.md` are compiled into `lb setup-agents`. `.agents/skills/loadbearer/SKILL.md` links to the same skill.
- `tests/integration.rs` runs the daemon in-process with local fake hosts; `tests/docs.rs` checks the guide covers every subcommand and that its examples parse.
- `deploy/loadbearer.service` is the systemd user unit.
- `README.md` is the plain-language product page; technical detail goes in `docs/REFERENCE.md`. The README pictures in `docs/img/` come from `docs/img/gen.py` (`python3 docs/img/gen.py docs/img`).

Test: `cargo test`. Rust is in `~/.cargo` (`source ~/.cargo/env` first).

Don't build on this box when another machine is free: several agents compiling here at once stall it. Run the checks on your working tree (uncommitted files included) through `lb`, which picks the freest machine that has cargo:

```sh
lb run --here --requires cargo --cpus 6 -- 'export CARGO_TARGET_DIR=$LB_CACHE/target; cargo fmt --check && cargo clippy --all-targets -j $LB_CPUS -- -D warnings && cargo test -j $LB_CPUS'
```

## Rules

- Commit as often as possible: small, focused commits.
- Small PRs, squash-merged as soon as they're green. Branch from fresh `main`, open a PR, and always **squash merge** (`gh pr merge --squash --delete-branch`). The repo only allows squash merges.
- Before pushing: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- When you add or rename a subcommand, update `docs/AGENT_GUIDE.md` (a test enforces it).
- Never commit a `CLAUDE.md`; it is gitignored. This file is the only agent instructions file in the repo.
