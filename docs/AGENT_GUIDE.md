# lb (loadbearer) cheat sheet

`lb` runs shell commands over SSH on whichever of your machines has free CPU, split by capacity; a daemon on this box schedules, you only use the CLI.

## Recipes
```sh
lb run -- 'cargo test --release'                   # 1. CI step: streams output, exits with the job's code
lb run --here -- 'cargo test'                      #    same, on your working tree (uncommitted files too)
lb run --cpus 4 -- 'make -j$LB_CPUS'               #    multi-core job: tell the tool how many cores it got
lb run --repo https://github.com/me/app.git --rev main --requires cargo -- 'cargo test'
lb run --repo https://github.com/me/app.git --requires cargo -- 'CARGO_TARGET_DIR=$LB_CACHE/target cargo test'  # deps stay built between jobs
lb batch jobs.txt                                  # 2. fan out: one command per line, summary at the end
lb shard --auto -- './sim --part $LB_SHARD --of $LB_SHARDS'   # 3. simulation over all free slots
lb shard -n 40 --timeout 2h -- 'python sim.py --seed $LB_SHARD'
lb shard -n 8 --mem 4G -- './sim --seed $LB_SHARD'  #    each shard needs 4 GB free RAM on its host
lb run --here --requires blender --gpus 1 --out 'frames/*' -- 'blender -b scene.blend -o //frames/f_#### -f 1'  # GPU render: sends the scene, copies the frame back
lb shard -n 4 --here --gpus 1 --out 'frames/*' -- 'blender -b scene.blend -o //frames/f_#### -f $((LB_SHARD+1))'  # frames land in shard-0/ .. shard-3/
lb run --gpus 1 --gpu-mem 10G -- 'python train.py' #    only on a GPU with at least 10 GB of memory
lb shard -n 8 --gpus 0.25 --gpu-mem 2G -- 'python eval.py --seed $LB_SHARD'  # small GPU jobs share GPUs
lb run --priority high -- 'cargo check'           #    quick check jumps the queue ahead of normal/low jobs
lb shard -n 400 --priority low -- './sim $LB_SHARD'   #  big background sweep: yields to everyone else
lb shard --auto --gpus 1 -- './render --part $LB_SHARD'  #  one shard per free GPU
lb run --requires colab --gpus 1 -- 'nvidia-smi'   #    on a Google Colab runtime (only while its notebook runs)
lb run --secret GH_TOKEN -- './deploy.sh'          #    pass $GH_TOKEN from your env; never saved or shown
lb hosts                                           # 4. machines, status, free slots
lb each -- 'uname -a'                              #    once on every online machine
lb status                                          # 5. recent jobs
lb logs 1a2b3c4d -f                                #    read or follow a job's output
lb cancel 1a2b3c4d                                 #    kill it (whole process tree, also on Windows)
```

## Job flags (run, batch, shard, each)
- `--requires TAG` (repeatable): host must have the tag; OS (`linux`/`windows`) and each host's name (as in `lb hosts`) is a tag, and so is each tool found on the host's PATH (`cargo`, `go`, `python3`, `node`, `docker`, `blender`; see TOOLS in `lb hosts`).
- `--gpus N` whole GPUs per job (default 0): the job gets them to itself and finds them in `LB_GPUS` and the vendor's variable: `CUDA_VISIBLE_DEVICES` (NVIDIA) or `ROCR_VISIBLE_DEVICES` (AMD, Linux hosts only). Hosts with a GPU have the tag `gpu` and a vendor tag, `nvidia` or `amd`: `--requires amd --gpus 1` for an AMD GPU. Without a vendor tag a job may get either; check `$LB_GPU_VENDOR`. `--gpus 0.5` (a share below 1) shares one GPU with other shared jobs, packed by share and `--gpu-mem`; `--gpus 1` stays exclusive and isn't starved by shared jobs. No isolation: keep a shared job within its share and memory.
- `--mem SIZE` RAM each job needs free on its host (`512M`, `4G`): fuller hosts are skipped, and memory promised to jobs that just started counts until a probe shows it. `--gpu-mem SIZE` with `--gpus N`: only GPUs with at least that much memory; alone or with a share: a shared GPU with that much free. A job bigger than every host fails at once (exit 76) and says why.
- `--cpus N` slots per job (default 1; the job sees N in `LB_CPUS`) · `--timeout 30m` kill after running this long · `--queue-timeout 10m` give up if no host takes it.
- `--priority low|normal|high` (default normal, also for batch/shard): queued jobs start highest priority first, then oldest first. Running jobs are never stopped. A waiting job keeps lower-priority jobs off the room it needs, so a wide `--cpus 8` job still gets its turn. Use `low` for big sweeps, `high` only for short jobs someone is waiting on.
- `--here` send the current git working tree (committed, uncommitted and untracked files; not ignored ones) and start in the same subdirectory. Max 256 MB compressed; cached per host, so reruns of an unchanged tree send nothing. `$LB_CACHE` is then per local repo.
- `--out GLOB` (repeatable) copy matching files (relative to where the job started; `**` recurses, `*` skips dotfiles) back when the job ends, also when it fails, into `--out-dir DIR` (default `.`); batch/shard/each put each job's files in `job-N/`, `shard-N/` or `HOST/`. Max 256 MB per job. Not on cancel or timeout.
- `--repo URL --rev REV` check out pushed code into the job dir instead · `--env K=V` (repeatable) · `--name NAME` · `--retries N`.
- `--secret NAME` (repeatable) passes your `$NAME` to the job without saving or showing it: `lb status`/`--json` show `NAME=***`. Use it for tokens instead of `--env`. `--secret NAME=VALUE` works too but lands in shell history. Queued jobs keep their secrets across a daemon restart when the daemon runs as its systemd unit; otherwise (or after `systemctl stop`) they fail with `error_kind` `secrets_lost` (`error` says why): resubmit. `lb doctor` says whether the daemon keeps them.
- `--cache-key NAME` share `$LB_CACHE` under this name instead of per repo (`[A-Za-z0-9_.-]`).
- `run --detach` prints the job id and returns at once · `batch/shard/each -q` hides the streamed output.
- Global: `--json` machine-readable output · `--url`/`LB_URL` and `--token`/`LB_TOKEN` to reach another daemon.
- Env inside every job: `LB_JOB_ID`, `LB_HOST`, `LB_SHARD`, `LB_SHARDS`, `LB_CPUS`, `LB_CACHE` (and `LB_GPUS`, `LB_GPU_VENDOR` and `CUDA_VISIBLE_DEVICES` or `ROCR_VISIBLE_DEVICES` with `--gpus`; shared jobs also `LB_GPU_SHARE`, `LB_GPU_MEM_MB`).
- Other commands: `lb init` (first-run setup: config and daemon service; `lb init --yes --host pc=my-desktop` asks nothing), `lb fetch ID` (copy a `--detach` job's `--out` files; once, within a day), `lb colab setup` and `lb colab secret` (lend Colab runtimes to lb, see below), `lb guide` (this sheet), `lb drain HOST` (no new jobs there, even after a daemon restart), `lb enable HOST`, `lb doctor`, `lb restart` (restart the daemon after an upgrade or config change, keeping running jobs; only when the user asks: every agent shares it), `lb setup-agents`, `lb completions bash` (shell completion script; also zsh, fish, powershell, elvish), `lb serve` (the daemon itself).

## Exit codes
- `lb run`: the job's own exit code (0 = success). `batch`/`shard`/`each`: 0 if every job succeeded, else 1.
- 2 bad usage · 69 daemon unreachable · 76 no eligible host · 78 config error
- 124 job timed out · 125 job setup failed (git clone/checkout) · 130 job cancelled · 255 host connection lost (or daemon restarted) on every retry

## JSON (`--json`, on stdout; streamed job output goes to stderr)
- `run`, `status ID`, `cancel`: a job: `{"id","state","host","exit_code","attempts","restart_reruns" (only when >0),"error","priority","duration_secs","gpu_ids","gpu_vendor","output","out_bytes","out_files","reconnecting_since","reconnecting_until","spec":{"command",...}}` (`priority`: low, normal or high; `reconnecting_since`: unix ms, only while a running job's connection is being restored)
- `batch`/`shard`/`each`: `{"ok":bool,"total":n,"succeeded":n,"jobs":[{"index","id","host","state","exit_code","duration_secs","command","output","out_files"}]}` (`out_files`: local paths of `--out` files)
- `status`: `[job, ...]` (no output) · `hosts`: `[{"name","status","os","cores","slots","free","used","external","busy","mem_free_mb","mem_total_mb","mem_reserved_mb","disk_free_mb","disk_total_mb","disk_low","load1","cpu_pressure","overloaded","fallback","tags","tools","gpus":[{"index","vendor","name","mem_mb","util","state","shared_jobs","share_used","mem_room_mb"}],"gpus_free","last_error","session_mode"}]` (GPU `vendor`: nvidia, amd or unknown; `state`: free, lb (a job has it to itself), shared or busy; `disk_low`: under `min_free_disk_mb` free, so no new jobs go there; `overloaded`: load above the core count, so no new jobs go there until it drops; `fallback`: the daemon's own machine, used only when the other hosts are full)
- `logs ID`: `{"id","state","output"}` · `doctor`: `{"ok":bool,"checks":[{"name","ok","detail","fix"}]}`
- `state` is one of queued, running, succeeded, failed, cancelled, timed_out, error. `output` keeps the last 64 KB.

## Gotchas
- Single-quote the command (`lb run -- 'echo $LB_HOST'`) or your local shell expands it first.
- A job holds `--cpus` slots but nothing stops it using every core: pass `$LB_CPUS` to parallel tools (`make -j$LB_CPUS`, `cargo build -j $LB_CPUS`, `cargo test -j $LB_CPUS -- --test-threads=$LB_CPUS`, `pytest -n $LB_CPUS`) and ask for as many `--cpus` as it will use.
- Jobs run at low CPU priority (nice 10; below-normal on Windows; unrelated to `--priority`, which orders the queue) so the machines stay usable; a busy machine gives them less CPU. Timing-sensitive benchmarks: ask the user to set `low_cpu_priority = false` for that host.
- Jobs run in bash (Git Bash on Windows) in a fresh temp dir that is deleted afterwards: bring results back with `--out`, print them or push them somewhere. Background processes a job leaves behind are killed when its command exits.
- `$LB_CACHE` is a dir on that host kept between jobs: one per `--repo` (or `--cache-key`), else one shared `default`. Put build output there (`CARGO_TARGET_DIR=$LB_CACHE/target`, `npm_config_cache=$LB_CACHE/npm`). Cargo still rebuilds the repo's own crates (a fresh checkout has new mtimes). It is per host, may be empty (first job there, or evicted when the host's caches pass `cache_max_gb`, 20 GB), and jobs running at once share it: cargo locks its target dir, other tools may need their own lock or a subdir per job.
- No stdin. Local files reach a job only through `--here` (a git repo is needed) or `--repo/--rev`. Private repos need git credentials on each host. A host's mirror of a repo that no job has used for 14 days is deleted (the next `--repo` job clones it again).
- A job's log is capped (100 MB by default): past it, the log keeps the first and the last output and says `[lb] ... output cut`. Pipe chatty commands through `tail -n 200`, or save big output somewhere that lasts.
- Ask for the tool the job needs, not an OS: `--requires cargo` for Rust, `--requires python3`, `--requires docker`. Not every machine has every tool; a tool no machine has fails at once with exit 76. A tool tag only means the command is on PATH: `docker` doesn't mean its daemon is running.
- Blender on Windows: write output with `-o //frames/f_####` (blend-relative, in a subdir). A plain relative `-o` lands in `C:\`, and Git Bash rewrites a bare `//name`.
- A GPU running something else (a game, another render: 50%+ busy) counts as taken until it calms down. Shared jobs (`--gpus 0.5`) get `XLA_PYTHON_CLIENT_PREALLOCATE=false` and `TF_FORCE_GPU_ALLOW_GROWTH=true` so JAX/TensorFlow don't grab the whole GPU; PyTorch doesn't preallocate. `--requires gpu` alone doesn't reserve a GPU; use `--gpus 1`.
- A host (say, a laptop) may be asleep or offline; jobs then go elsewhere or wait in the queue (`--queue-timeout`).
- A dropped connection (Wi-Fi blip, a laptop that slept) doesn't stop a running job: it stays `running` (`lb status` shows `reconnecting`) and the daemon picks it up on the same host when it answers, for up to 10 minutes (`reconnect_secs`); only then does it run again elsewhere, using a retry. `lb cancel` and `--timeout` work meanwhile.
- A daemon restart (every deploy) leaves running jobs running; the new daemon picks them up where they are, with their output, exit code and `--out` files. If a job printed more than `max_log_mb` (100 MB) meanwhile, its host kept only the newest part, and the log marks the gap. Only a job whose host rebooted or that was killed with its worker meanwhile runs again from the start; its first 3 such reruns don't use one of its `--retries` (`restart_reruns` in its JSON counts them), and one still in setup (clone, `--here` upload) after 20 s runs again without using one. A job whose host can't be reached after the restart waits for it up to 30 minutes (`unreachable_grace_secs`, shown in `lb status`), then runs again elsewhere, using a retry. A real stop (`systemctl --user stop`) kills running jobs and queues them again (no retry used). Commands that follow jobs (run, logs -f, batch, shard, each) wait up to 60 s for the daemon to come back and carry on; after that they exit 69, and `lb logs 1a2b3c4d -f` picks the job up again.
- Never interactive. If something fails, run `lb doctor` for exact fixes.

## Colab hosts
- A Colab host (`colab` in `lb hosts`) is online only while the user's Colab notebook runs, and it costs their compute units. It takes only jobs that ask for it: `--requires colab` (plain jobs never go there). Add `--gpus 1` for its GPU.
- Offline is normal; jobs for it queue until a runtime connects. Ask the user before starting long Colab work. The runtime is released after it has been idle for a while.
