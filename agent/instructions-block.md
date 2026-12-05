# loadbearer (`lb`): run jobs on my machines

`lb` runs shell commands over SSH on contabo (this box), pc and laptop, split by free CPU. A daemon (`loadbearer.service`) does the scheduling.
- Use it for CI, tests, builds, benchmarks and simulations, for heavy, parallel or long jobs, and whenever I say "offload", "spread load" or "use my other machines".
- Run `lb guide` once for the cheat sheet. `lb each -- 'cmd'` runs on every machine; `lb run -- 'cmd'` passes the job's exit code through; `--json` for parsing.
- `--gpus 1` gives a job a GPU to itself (pc and laptop have NVIDIA GPUs); use it for renders and other GPU work. A Google Colab runtime joins as host `colab` while its notebook runs; it costs compute units, so it takes only `--requires colab` jobs.
- Windows hosts run Git Bash and have no cargo (use `--requires linux` for Rust). `lb doctor` prints fixes when something is wrong.
