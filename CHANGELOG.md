# Changelog

All notable changes to loadbearer are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [semantic versioning](https://semver.org/): while loadbearer is 0.x, a minor release may change the config, the HTTP API, `--json` output or the files in `state_dir`, and each such change is listed here with what to do. See [Versions and upgrading](docs/REFERENCE.md#versions-and-upgrading).

## [Unreleased]

## [0.1.0] - 2026-12-06

The first public release.

### Added

- Install with one line: `install.sh` downloads a prebuilt, checksum-verified `lb` for Linux or macOS from the GitHub release, and `lb init` writes the config and the systemd unit.
- `lb` and its daemon (`lb serve`, a systemd user service): run shell commands over SSH on your Linux and Windows (Git Bash) machines, placed by free CPU after probing each machine's load, memory, disk, GPUs and tools. Nothing to install on the machines beyond `ssh` and `bash`.
- Ways to run work: `lb run` (exits with the job's exit code), `lb batch`, `lb shard` (`LB_SHARD`/`LB_SHARDS`), `lb each` (once per machine), with `--json` output and fixed exit codes for scripts and CI.
- Sending code and getting results back: `--here` runs a snapshot of your git working tree (uncommitted files too), `--repo`/`--rev` checks out a revision, `--out GLOB` copies result files back, and `LB_CACHE` keeps a directory between jobs for incremental builds.
- Scheduling: `--cpus`, `--gpus` (a whole GPU per job), `--mem`, `--gpu-mem`, `--requires` (host names, OS, and tools found on each host's `PATH`), `--priority low|normal|high`, timeouts, queue timeouts and retries. Jobs run at low CPU priority by default so the machines stay usable.
- Reliability: workers that stay open cut per-job overhead, a job whose connection drops is retried elsewhere, and a daemon restart reruns the jobs it interrupted. Clients following a job ride out a restart.
- Safety: the API listens on loopback (a token is required otherwise), `state_dir` is kept private, `--secret` values are never saved or shown, job logs are capped (`max_log_mb`), and hosts low on disk get no new jobs.
- Google Colab runtimes can join as hosts while their notebook runs (`lb colab`).
- Shell completions (`lb completions`) and a man page (`lb man`).
- For AI agents: `lb guide` prints a cheat sheet, `lb setup-agents` installs a skill for Claude Code, Codex and Antigravity, and `lb doctor` checks the setup and prints exact fixes.
- `lb drain HOST` lasts across daemon restarts until `lb enable HOST`: the drained hosts are saved in `drained.json` in `state_dir`.
- Upgrades: `lb` warns on stderr when the daemon runs another version, and `lb doctor` fails its `version` check. A daemon that finds jobs in `jobs.json` it can't read skips them, keeps the file as `jobs.json.unreadable-<ms>` and starts anyway, instead of losing the job history.
- Overload awareness: a Linux host whose 1-minute load is above its core count (with CPU pressure from `/proc/pressure/cpu` confirming it where the kernel has PSI) gets no new jobs until the load drops, and `lb hosts` says why (`overloaded: load 17 on 8 cores`). The daemon's own machine is a `fallback` host by default: it only gets jobs no other host has room for (`fallback = false` turns that off).

[Unreleased]: https://github.com/JustinasLa/loadbearer/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/JustinasLa/loadbearer/releases/tag/v0.1.0
