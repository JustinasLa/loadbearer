---
name: loadbearer
description: Run shell commands on the user's machines with the `lb` CLI (loadbearer), which spreads work over SSH by free CPU and GPU. Use it when running CI, tests, builds, benchmarks, simulations or GPU renders; for heavy, parallel or long-running jobs; when asked to "offload", "spread load", "use my other machines", or to run something on all/each of the user's machines or on a specific one by name (`lb hosts` lists them).
---

# loadbearer (`lb`)

`lb` is on PATH. A daemon on this box runs each job on whichever machine has room and streams the output back.

1. Run `lb guide` first: it prints the cheat sheet (recipes, flags, exit codes, JSON shapes).
2. Common: `lb each -- 'uname -a'` (once per machine), `lb run -- 'cmd'` (one job, exit code passes through), `lb run --here -- 'cargo test'` (on this git working tree, uncommitted changes included), `--out 'dist/**'` (copies result files back), `lb shard -n N -- 'cmd $LB_SHARD'`, `lb run --gpus 1 -- 'render ...'` (gets a GPU to itself; NVIDIA or AMD, `--requires amd` for AMD only; `--gpus 0.5` shares one with other small jobs), `lb hosts`. For memory-hungry jobs add `--mem 4G` (only hosts with that much RAM free) and with GPUs `--gpu-mem 10G` (only GPUs that big). Need a tool? `--requires cargo` (or `python3`, `node`, `docker`...) runs only where it is installed. Builds: `$LB_CACHE` is a dir kept between jobs (per repo, per host), so `lb run --repo URL -- 'CARGO_TARGET_DIR=$LB_CACHE/target cargo test'` keeps dependencies built. Other agents share the queue: add `--priority low` to big sweeps and `--priority high` only to short jobs someone is waiting on. A Colab GPU runtime (when the user has one running) takes only `--requires colab` jobs. Jobs run at low CPU priority, so the user's machines stay responsive.
3. Multi-core jobs: ask for `--cpus N` and use `$LB_CPUS` in the command (`make -j$LB_CPUS`, `cargo test -j $LB_CPUS`) so the job uses only the cores it was given.
4. Single-quote the command. Add `--json` for machine-readable output. If anything fails, run `lb doctor`.
5. Pass tokens and passwords with `--secret NAME` (the value comes from your `$NAME`), never `--env` or the command line: `lb` doesn't save or show secret values.
