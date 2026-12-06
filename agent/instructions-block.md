# loadbearer (`lb`): run jobs on my machines

`lb` runs shell commands over SSH on this box and my other machines (`lb hosts` lists them), split by free CPU. A daemon (`loadbearer.service`) does the scheduling.
- Use it for CI, tests, builds, benchmarks and simulations, for heavy, parallel or long jobs, and whenever I say "offload", "spread load" or "use my other machines".
- Builds and tests of the code you're editing: `lb run --here --requires cargo -- 'cargo test'` sends your working tree (uncommitted files too) to the freest machine, so several agents don't all compile on this box.
- Run `lb guide` once for the cheat sheet. `lb each -- 'cmd'` runs on every machine; `lb run -- 'cmd'` passes the job's exit code through; `--json` for parsing.
- `--gpus 1` gives a job a GPU to itself (NVIDIA, or AMD on Linux; `--requires amd` or `--requires nvidia` picks one); use it for renders and other GPU work, and `--gpus 0.5` (or `--gpu-mem 4G` alone) for small jobs that can share a GPU. A Google Colab runtime joins as host `colab` while its notebook runs; it costs compute units, so it takes only `--requires colab` jobs.
- Windows hosts run Git Bash. Not every machine has every tool: ask for the one the job needs, e.g. `--requires cargo` for Rust (`lb hosts` lists each machine's tools). `lb doctor` prints fixes when something is wrong.
