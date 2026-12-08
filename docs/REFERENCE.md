# loadbearer reference

The technical details behind the [README](../README.md): how scheduling and execution work, every config key, the CLI, the HTTP API, security and limits. Colab runtimes have their own guide: [COLAB.md](COLAB.md).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.sh | sh
sudo ln -sf ~/.local/bin/lb /usr/local/bin/lb        # so non-login shells (and agents) find it
lb init                                             # config, systemd user service, then the doctor checks
lb doctor                                           # checks everything again later, prints fixes
lb hosts                                            # all machines online?
lb each -- 'uname -a'                               # once on every machine
lb run --here -- 'cargo test'                       # this folder's tests on one machine; exits with their exit code
lb run --gpus 1 -- 'nvidia-smi'                     # a job with a GPU to itself
lb run --gpus 0.5 --gpu-mem 3G -- 'python eval.py'  # half a GPU, with 3 GB of its memory
lb run --mem 4G -- './sim'                          # only where 4 GB of RAM is free
```

**install.sh** detects the OS and CPU, downloads `lb-<target>.tar.gz` from the latest [GitHub release](https://github.com/JustinasLa/loadbearer/releases), checks it against the release's `SHA256SUMS` (it stops on a mismatch) and installs `lb` into `~/.local/bin`, replacing an older one. It changes nothing else: `lb init` then writes the config and the systemd unit. Settings, as environment variables before `sh`:

| Variable | Default | |
|---|---|---|
| `LB_VERSION` | latest release | a tag, e.g. `v0.1.0` |
| `LB_INSTALL_DIR` | `~/.local/bin` | where `lb` goes |

To read the script before running it: `curl -fsSLO https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.sh`, then `sh install.sh`.

**Windows** (the client only; the daemon needs Linux), in PowerShell:

```powershell
irm https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.ps1 | iex
```

It installs `lb.exe` into `%USERPROFILE%\.local\bin` and adds that to your user PATH (`LB_NO_MODIFY_PATH=1` skips that). In Git Bash, the `install.sh` line above does the same, without the PATH change. Windows machines don't need `lb` to run jobs: they are reached over SSH.

**Prebuilt targets**: `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` (static, so they run on any distro, including Alpine and old glibc), `aarch64-apple-darwin` and `x86_64-apple-darwin`, and `x86_64-pc-windows-msvc` (also used on Windows on Arm). macOS and Windows get the CLI, to submit jobs to a daemon elsewhere with `--url`; neither is a supported daemon, and macOS isn't a host yet (see [Limitations](#limitations)). Every target is built and run natively in CI, and installed through `install.sh` or `install.ps1` before a release is published. Linux and macOS archives are `.tar.gz` holding `lb`; the Windows one is a `.zip` holding `lb.exe`; each also holds `README.md` and has a `.sha256` next to it.

**From source** (Rust 1.88 or newer):

```sh
cargo install --locked --git https://github.com/JustinasLa/loadbearer   # puts lb in ~/.cargo/bin
# or from a checkout:
cargo build --release && install -m 755 target/release/lb ~/.local/bin/lb
```

Then `lb init` as above; the unit it writes runs whichever `lb` you started it with.

**Updating**: run the install line again (or `cargo install` again), then `lb restart`. If the binary moved (say from `~/.cargo/bin` to `~/.local/bin`), run `lb init --keep-config` instead. Queued jobs wait and running ones keep running and are picked up again (see **Daemon restarts** below).

### `lb restart`

Restarts the daemon, for an upgrade or a config change, and keeps running jobs (see **Daemon restarts** below).

- **Under the systemd unit** (`lb init` installs it), it runs `systemctl --user restart loadbearer`: running jobs keep running and queued jobs keep their `--secret` values; the stop takes up to 20 s more while a job is still in setup, which it lets finish. It does so only when the daemon that answers at the config's `listen` (or `--url`) is the unit's main process. It waits up to 30 s for the new daemon to answer, then up to 30 s more for it to reach the host of every job that was running, and prints what became of each: `picked_up` (followed again, as if nothing happened), `rerun` (nothing of it was left on its host, so it runs again from the start), `lost` (nothing was left and it can't run again: no retries left, `--secret` values lost, or cancelled meanwhile), `unreachable` (its host can't be reached; the daemon keeps trying for up to `unreachable_grace_secs`, then runs it elsewhere) or `pending` (not reached yet). If the new daemon runs another build than `lb` (another version, or another git commit), it says the unit starts another binary: `lb init --keep-config` points it at this one.
- **A unit installed by an older `lb`** (`KillMode=mixed`, or no `FileDescriptorStoreMax`) would kill the jobs on the daemon's machine or drop secrets, so `lb restart` refuses (exit 78) and says to run `lb init --keep-config`, which installs the current unit and restarts the daemon through it. `lb doctor`'s `service` check reports the same.
- **Any other daemon** (`lb serve` in a terminal, or a daemon whose pid isn't the unit's) isn't touched: lb can't start it again, so it says what to do (stop it with `kill PID`, whose SIGTERM leaves running jobs running, and start `lb serve` again; running jobs are picked up, queued jobs lose their `--secret` values) and exits 1.
- No daemon answering: exit 69, with how to start it.

`--json` prints `{"restarted", "via": "systemd"|"manual", "version", "build", "jobs": [{"id", "host", "state"}], "fix"}` (`build` is the new daemon's git commit, left out when it reports none). The same report is in `GET /recovery` (`started_ms` and `jobs`), which keeps the jobs a daemon found running at startup until it stops.

### `lb init`

First-run setup, in three steps:

1. **Config.** Writes `~/.config/loadbearer/config.toml` (mode 600): this machine as a local host (named after its hostname; `--local-name NAME`, or `--no-local` to keep jobs off it) plus the machines you pick. At a terminal it lists the `Host` aliases in `~/.ssh/config` (and files it `Include`s) and asks which to add; `--host [NAME=]ALIAS[:linux|:windows]` (repeatable) picks them without asking, and `--yes` never asks. Without `:OS`, lb asks each machine over ssh (`BatchMode`, 5 s connect timeout); one it can't reach is written as `linux` with a comment, so check it. It refuses to replace an existing config: `--force` replaces it, `--keep-config` keeps it and only does the next step.
2. **Service.** Installs `~/.config/systemd/user/loadbearer.service` from the copy of [`deploy/loadbearer.service`](../deploy/loadbearer.service) built into `lb`, with `ExecStart` set to the running `lb` binary's real path (and `--config` when the config is not at the default path). A changed unit is saved as `loadbearer.service.bak` first. Then `daemon-reload`, `enable`, and `start` (or `restart` if it was running and the config or unit changed: running jobs keep running). It warns when linger is off (`loginctl enable-linger $USER` keeps the daemon running after you log out). Without a systemd user manager (macOS, WSL without systemd, containers) it installs nothing and tells you to run `lb serve` yourself; `--no-service` skips this step.
3. **Checks.** Waits a few seconds for the daemon to probe the hosts, then prints the `lb doctor` checks.

It exits 0 once the config and service are in place: the checks are a report (`doctor.ok` in `--json`, next to `config`, `hosts` with each `os_source`, `service` and `warnings`). Rerun `lb init --keep-config` after moving the `lb` binary.

AI agents: `lb guide` prints a compact cheat sheet, and `lb setup-agents` installs a skill and instructions for Claude Code, Codex and Antigravity (see [Agents](#agents)).

## Internals

- **Daemon** (`lb serve`) runs on an always-on machine. It probes every host every `probe_interval_secs` (10 s) with a timeout: core count, busy cores, free and total memory and free disk (Linux: `nproc`, a 0.2 s `/proc/stat` sample, `/proc/loadavg`, CPU pressure from `/proc/pressure/cpu` where the kernel has it, `MemAvailable` (or `MemFree + Buffers + Cached` where the kernel has no `MemAvailable`, as on WSL1) and `MemTotal`; Windows Git Bash: `nproc` plus PowerShell `Win32_Processor.LoadPercentage` and `Win32_OperatingSystem.FreePhysicalMemory` and `TotalVisibleMemorySize`; both: GNU `df` on the filesystem that holds `base_dir`, or its nearest existing parent; and which of the configured `tools` are on PATH). The probe runs through the same shell as jobs, so it sees the same `PATH`; it looks each tool up with bash's `hash` (no fork) and ignores the Microsoft Store's `python3` stand-in that only says "Python was not found". A host with less than `min_free_disk_mb` free gets no new jobs until a later probe finds room; `lb hosts` says so in its NOTE column, and `lb doctor` warns below 5 GB, for the hosts and for the daemon's `state_dir`. A host that fails `offline_after` probes in a row goes offline and comes back on the next good probe.
- **Scheduler**: a job needs `cpus` slots and must match its `requires` tags (the OS name and the host name always count as tags, and so does each tool the last good probe found, e.g. `cargo`). Before a host's first good probe it has no tool tags; a job asking for a tool can still be submitted while some host hasn't answered yet, and waits for it. Once every host has been probed, a tool no host has fails with "no eligible host" (exit 76). A host's capacity is `slots - reserve_cores`; its load is our running cpus plus busy cores that aren't ours (rounded down). Each job goes to the eligible online host with the lowest `(used + external + cpus) / capacity`, so N identical jobs split in proportion to capacity. A **fallback** host (by default the daemon's own machine, the one without `ssh`) only gets a job when no other eligible host has room for it; set `fallback = false` to treat it like the rest. **Overload**: busy cores can't go above the core count, so they can't show work that is waiting for a core. A Linux host whose 1-minute load is above its core count is *overloaded* and gets no new jobs until the load drops back under it (`lb hosts` notes `overloaded: load 17 on 8 cores`). Where the kernel reports CPU pressure (PSI; not WSL1), the `some avg10` value must also be at least 20%, so a load made of tasks stuck on disk or network I/O doesn't count. The load average is a one-minute moving average, so a host stays out for a minute or more after the excess work ends rather than flapping in and out; Windows hosts have no load average and use busy cores only. `respect_external_load = false` turns this off too. Jobs that don't fit wait in the queue (see **Queue order**); a job no configured host could ever run (missing tags, more slots, RAM or GPUs than any host has) is refused at submit with `no_eligible_host` (exit 76) and the requirement that rules every host out. Slots are bookkeeping, not a hard limit: a job gets its count in `LB_CPUS` and should size its own parallelism with it (`make -j$LB_CPUS`, `cargo test -j $LB_CPUS`); lb sets no tool-specific variables such as `MAKEFLAGS`. A **dedicated** host (Colab hosts by default) only takes jobs that require its name or one of its own tags.
- **Queue order**: each job has a priority, `low`, `normal` (the default, also for `batch` and `shard`) or `high`. The queue is tried highest priority first, then oldest first, then in submission order; a job requeued after a lost connection goes back to that place. The order comes from fields saved in `jobs.json`, so queued jobs keep it across a daemon restart. A job that doesn't fit yet doesn't hold up the jobs behind it, and a running job is never stopped for a more important one. To stop small jobs from taking every slot that frees while a wide job (`--cpus 8`) waits, a waiting job **claims** its cpus, GPUs and `--mem` on every host it could ever run on (its GPU claim holds back the biggest free GPUs, or drains shared ones; see **Shared GPUs**), and jobs of lower priority only start in the room left after the claims. Jobs of the same priority still fill gaps around it, and lower-priority jobs keep using hosts the waiting job can't run on. `lb status` shows a `PRIO` column when some job isn't normal; `--json` jobs always carry `priority`.
- **GPUs**: the probe also asks each vendor's tool for index, name, memory and utilization: `nvidia-smi` for NVIDIA, and `rocm-smi --json` for AMD (or, where only the newer `amd-smi` is installed, `amd-smi static` and `amd-smi metric`). A tool that isn't on the job shell's `PATH` costs nothing (`command -v` is a bash builtin). A job with `--gpus N` needs N whole GPUs of one vendor on one host that are neither held by another lb job nor at 50%+ utilization from other work (a game, another render). It gets them to itself and finds their indices in `LB_GPUS`, its vendor in `LB_GPU_VENDOR`, and the vendor's own variable: `CUDA_VISIBLE_DEVICES` (with `CUDA_DEVICE_ORDER=PCI_BUS_ID`) for NVIDIA, `ROCR_VISIBLE_DEVICES` for AMD. The ROCm runtime that HIP, OpenCL and PyTorch sit on reads `ROCR_VISIBLE_DEVICES`; lb doesn't also set `HIP_VISIBLE_DEVICES`, which would filter a second time after ROCm has renumbered the visible GPUs from 0. Indices are the vendor tool's own (`nvidia-smi`'s, rocm-smi's `GPU[N]`), so a box with both kinds has an NVIDIA GPU 0 and an AMD GPU 0. Hosts with a usable GPU get the tag `gpu`, plus `nvidia` and/or `amd` for the vendors they have; `--requires amd` sends a job to an AMD host and, on a host with both, only to its AMD GPUs. `gpus = 0` in the config keeps jobs off a host's GPUs.
- **Shared GPUs**: `--gpus 0.5` (any share below 1, `gpus` in the API) asks for part of one GPU, and `--gpu-mem SIZE` without `--gpus` asks for that much of a GPU's memory; with both, the job needs both. Shared jobs land on GPUs that no lb job has to itself and that aren't busy with other work, as long as their shares add up to at most 1 and the GPU has the memory. Its **memory room** is its total minus the larger of (a) what the last probe saw in use, by anything, plus what shared jobs started since then were promised (the same 10 s settling as `--mem`) and (b) everything our shared jobs there were promised, so a job that hasn't allocated yet, or only peaks later, still counts in full. On a GPU of unknown size only the shares count. Among GPUs with room, a shared job takes the fullest, so shared jobs pack together and leave other GPUs idle. A whole-GPU job (`--gpus N`) needs idle GPUs: none of our jobs on them, shared or not. So shared jobs can't starve it, a whole-GPU job that is waiting holds back one GPU on each host it could run on (an idle one if there is one, else the one our shared jobs use least) from new shared jobs of the same or lower priority and from all lower-priority jobs: that GPU drains as its shared jobs end, and the waiting job gets it. A waiting shared job likewise holds back a GPU from lower-priority jobs. Shared jobs get the same variables as whole-GPU jobs, plus `LB_GPU_SHARE` (e.g. `0.5`; `0` with `--gpu-mem` alone) and `LB_GPU_MEM_MB` with `--gpu-mem`. They also get `XLA_PYTHON_CLIENT_PREALLOCATE=false` and `TF_FORCE_GPU_ALLOW_GROWTH=true`, because JAX and TensorFlow otherwise grab most of the GPU's memory at start; a job's own `--env` overrides them. `lb hosts` notes `GPU 0 shared by 2 jobs (75% held, 1.9G free)`; in `--json` a shared GPU has `state` `shared`, `shared_jobs`, `share_used` (0 to 1) and `mem_room_mb`. Colab GPUs work the same way, for jobs that `--requires colab`.
- **Memory**: a job with `--mem SIZE` (`mem_mb` in the API) only goes to a host with that much RAM free; jobs without it ignore memory. Probes are up to `probe_interval_secs` old and a job that just started hasn't allocated its memory yet, so the daemon counts each running `--mem` job's amount as *reserved* until a probe that began at least 10 s after the job started has finished. A host's room for a `--mem` job is then `probed free - reserved` (`mem_free_mb - mem_reserved_mb` in `lb hosts --json`; `lb hosts` shows it as `MEM_FREE`, e.g. `5.5G/16G`). After that the probe is trusted to include the job, so its memory isn't counted twice. Memory a finished job frees counts again at the next probe. `--mem` is a placement check, not a limit: lb doesn't stop a job from using more. `--gpu-mem SIZE` (`gpu_mem_mb`) with `--gpus N` only uses GPUs whose total memory is at least that, so a 10 GB job skips a 6 or 8 GB card; without `--gpus`, or with a share, it asks to share a GPU with that much room (see **Shared GPUs**). Sizes take `K`, `M`, `G` or `T` (binary units).
- **Colab**: a Google Colab runtime can't take incoming connections, so its notebook opens a reverse ssh tunnel to the daemon's machine and lb reaches it at `root@127.0.0.1:<port>` with a pinned host key. It is online only while the notebook runs. See [COLAB.md](COLAB.md).
- **Agentless execution**: the daemon pipes a generated bash script to `ssh <alias> <shell>` (or runs the shell locally) and keeps that shell open as a **worker**. The script is wrapped in `main() { ... }; main` so bash parses it all first; after that the worker reads one line per job from the same stdin, so a job costs a network round trip and two processes (the subshell that runs it and the `tee` below; three on Git Bash, which adds a `head`) instead of a new ssh session and a new shell. The rest of a job's bookkeeping uses shell builtins, because every process costs tens of milliseconds on Git Bash. Lines are plain ASCII (`$'...'` quoting) and the command runs with `eval` in a subshell, with stdin on `/dev/null`. The worker answers on its stdout, which carries the job's output too, with **markers**: lines `\x1eLB:<nonce>-<marker>` (`\x1eLB:<nonce>-EXIT 3`; one can follow output that didn't end in a newline), where the nonce is 16 hex digits from the OS's random source that the daemon makes for each worker session and puts in its script. The daemon takes only lines with its session's nonce as markers and passes everything else on as output, so a job that prints lines like them (lb's own tests print a worker's raw output) can't end itself, change its exit code or lose output. The job doesn't see the nonce: the script sets it outside `main` and the job's subshell unsets it. A worker that picks a job up after a restart or a lost connection has a nonce of its own, and the copy of the output it reads back from the host holds only the job's own output, so the same holds there. Each job gets a fresh directory under `~/.loadbearer/work`, deleted afterwards (workers make and delete them in batches). With `--repo/--rev` it updates a mirror in `~/.loadbearer/cache` (guarded by a portable `mkdir` lock with a stale timeout), makes a shared clone and checks out `rev` (then `origin/rev`) detached. Each job that uses a mirror touches its `lb-used` file. At most once an hour, when a worker deletes finished work dirs, it also deletes mirrors whose `lb-used` is older than `prune_mirrors_days`, plus clones left half done; it takes the mirror's lock first without waiting, so a mirror that a job is fetching or cloning is skipped. With `--here` it checks out a snapshot of the submitter's working tree instead (see **Snapshots**). Jobs see `LB_JOB_ID`, `LB_HOST`, `LB_SHARD`, `LB_SHARDS`, `LB_CPUS` (their `--cpus` slot count), `LB_CACHE`, any `--env` and `--secret`, and with `--gpus` also `LB_GPUS`, `LB_GPU_VENDOR` and `CUDA_VISIBLE_DEVICES` or `ROCR_VISIBLE_DEVICES` (shared jobs also `LB_GPU_SHARE` and `LB_GPU_MEM_MB`).
- **Job cache** (`LB_CACHE`): a dir under `~/.loadbearer/jobcache` that is kept between jobs so builds can be incremental (`CARGO_TARGET_DIR=$LB_CACHE/target cargo test`). With `--repo`, cargo keeps the dependencies but rebuilds the repo's own crates, because every checkout is fresh and its files have new mtimes; measured on this repo, `cargo test --no-run` went from 77 s to 24 s on the second run. A job that copies the checkout into the cache keeping unchanged files' mtimes (`rsync -a --checksum ./ "$LB_CACHE/src/"`, then build there) got it to 5 s, but two such jobs at once would share that copy. Its scope is `--cache-key NAME` if given, else one per `--repo` URL (the same key as the git mirror), else `default`. It is per host: a job on another host starts with that host's copy. Jobs running at the same time get the same dir and are responsible for using it safely (cargo locks its target dir; give other tools a lock or a subdir per job). A job marks its scope used and busy with shell builtins only, so this adds no process per job. At most every 5 minutes per host, a finished job starts a background check: one `du` over all scopes, and when they total more than the host's `cache_max_gb`, it deletes the least recently used scopes (by the end of their last job) until under the cap. It skips scopes a running job is using (checked by the worker's pid, which also works across Git Bash sessions on Windows) and scopes used in the last minute. A scope is renamed before it is deleted, so a job never sees one half removed.
- **Snapshots** (`--here`): the CLI builds a commit with no parent from the working tree with a temporary `GIT_INDEX_FILE` (`git add -A`, `write-tree`, `commit-tree`), so the user's index, stash, branches and refs stay as they were. Author, committer and dates are fixed, so the same tree always gives the same commit id. It packs the commit (`git pack-objects`, at most 256 MB) and uploads it with `PUT /snapshots/<commit>` unless `GET` says the daemon has it already; the daemon keeps it in `state_dir/snapshots` (a bare git repo, `store.git`, plus the full pack of each snapshot that wasn't sent as a delta). Every 10 minutes it deletes snapshots no queued or running job needs that nobody used for a day (a `GET` or a job counts as a use), then, while all of them take more than `snapshot_max_gb`, the least recently used ones down to 80% of it. Snapshots used in the last 10 minutes stay even then, since their jobs may not be submitted yet; a job that names a snapshot the daemon no longer has is refused (`upload it first`), and a later `lb run --here` uploads it again. A snapshot dropped from `store.git` frees its space at the next repack (`git gc --prune=now`, refs kept as files): right away when the store was over the cap, else at most every 30 minutes. Uploads wait while it runs. The job line names the commit. A worker that doesn't have it in `~/.loadbearer/cache/here/<commit>.git` prints the marker `NEED <commit>` and the daemon answers on the same stdin with a length line and the pack as base64 lines, which the worker reads with `head -c` (so it works through the PowerShell pump and in per-job sessions, where the data is sent with the job line instead). A lock makes one worker per host fetch it; the others wait and reuse it. The job gets a shared clone (`core.autocrlf=false`, so files keep the submitter's bytes) checked out detached at the snapshot, and starts in the subdirectory `lb` was run from. Unless `--cache-key` is given, `LB_CACHE` is scoped to the submitter's repository path. Unused cached snapshots are deleted on the host after two days, and when its `cache/here/store.git` takes more than `snapshot_max_gb`, the least recently used ones go first, down to 80% of it; those used in the last hour or checked out in a work dir stay. Each host does this at most every 30 minutes, in the background when a worker starts, with a repack under the store's lock (skipped if a job holds it).
- **Result files** (`--out GLOB`): after the command ends and its process group is killed (not after a cancel or timeout), the worker expands the globs in the dir the job started in (bash `globstar` and `nullglob`: `**` recurses, `*` skips dotfiles, a glob that matches nothing is noted in the log), checks the total with `du` and, if it is at most 256 MB, prints the marker `OUT-BEGIN`, then `tar -ch` of the matches (symlinks followed) as base64 lines that are each a `D <base64>` marker, then `OUT-END <tar exit code>`. Because every data line is a marker, stray output can't be mistaken for data. The daemon decodes it into `state_dir/out/<id>.tar` (enforcing the same limit), sets the job's `out_bytes` and keeps the archive until the CLI fetches it (`GET /jobs/{id}/out`, then `DELETE`), the job leaves the history, or a day passes. The CLI unpacks only regular files and directories, refuses absolute and `..` paths, and puts each job of a batch/shard/each in its own subdir (`job-N`, `shard-N`, the host name) of `--out-dir` so jobs never overwrite each other's files.
- **Job history**: a finished job stays for `history_hours` (24) after it ends, with its log (`state_dir/logs/<id>.log`) and its `--out` files if not fetched yet (those go after a day in any case), so `lb status`, `lb logs` and `lb fetch` still find it; then all of it is deleted together. Two caps forget the oldest finished jobs sooner, so memory and disk stay bounded: more than 50,000 of them (a day of a sweep that runs 2,000 jobs an hour; about 1 KB each on disk), or more than 10 GB of their logs and `--out` files together (checked every 10 minutes). Unfinished jobs are saved in `jobs.json` in `state_dir`, rewritten every 2 s while anything changes. A finished job is appended once to `history.jsonl`, one JSON line per job, which is written whole only at startup and when half its lines are of jobs it no longer keeps: so a long history doesn't make the 2 s saves bigger (50,000 jobs in `jobs.json` would be 45 MB written every 2 s during a sweep). After a crash, a last line cut short is dropped. `lb status` asks only for the last 30 jobs (`GET /jobs?last=30`); `lb status --all` gets them all.
- **Workers**: each host keeps `warm_sessions` (2) idle workers open, so the first job doesn't wait for a session either. A burst starts more, one per running job; a worker runs one job at a time, is reused as soon as its job ends, and extra idle ones close after a minute. A worker that died while idle (a laptop that slept) is replaced without counting as a failed attempt. The first worker on a host checks that the shell really can read from a stdin that stays open. Windows hosts whose ssh default shell is PowerShell can't (bash started there reads garbage from an empty stdin), so there PowerShell starts bash and forwards the lines; a shell that can't do either gets one ssh session per job. `lb hosts --json` shows which as `session_mode` (`worker`, `worker-powershell`, `per-job`).
- **Exit codes and failures**: the command runs as a `set -m` background job (its own process group) with a pidfile; the worker prints the marker `EXIT <code>` when it ends and then kills whatever the job left running in the background. Before it reports the end it waits for the copy of the job's output to finish, for as long as the copy makes progress (a busy host can take seconds). A process that escaped the kill (`setsid`, a daemon) can hold the output open forever, so the worker stops waiting once the copy has made no progress for 2 s while such a process holds it (Linux finds it in `/proc/*/fd`; Git Bash can't tell, so any 2 s without progress), after 10 s unless it knows nothing else holds it, and after 60 s in any case; the log then says `loadbearer: a process the job left running still holds its output; stopped waiting for it`. A job that ends without that marker lost its connection: the host is marked suspect and re-probed. If the command had started, it most likely still runs there (it doesn't depend on the session, see **Daemon restarts**), so the daemon **reconnects**: it starts a worker on the host that picks the job up with the same `attach` op a restarted daemon uses, right away and then with backoff (1 s, 2 s, 4 s, … up to `probe_interval_secs`) while the host can't be reached. Meanwhile the job stays `running`, holds its room on the host and carries `reconnecting_since` (`lb status` shows it as `reconnecting`); `lb cancel` and `--timeout` still end it. Once the host answers, the same attempt goes on: its output continues where the log stopped, and its exit code and `--out` files come back; no retry is used. If the host stays unreachable for `reconnect_secs` (600 s; the window starts again each time a worker reaches the job), or answers but nothing of the job is left (it rebooted), the attempt is lost: the job is requeued on another host up to `max_retries` times, else it ends as `error` (`error_kind` `transport`). A connection lost before the command started (clone, snapshot) skips the reconnect and goes straight there. After a lost attempt, or a cancel or timeout while the host was unreachable, a cleanup runs on the host, retried every `probe_interval_secs` until the host answers: it kills what is left (the cancel kill below) and deletes the attempt's `run/<id>.*` files and its work dir. The job doesn't go back to that host before it has run, so two copies never run there. Pending cleanups are saved in `left_behind.json` in `state_dir` (`lb hosts` shows them as the host's `left_behind`), so a restart doesn't forget them. `reconnect_secs = 0` turns reconnecting off. Output (stdout + stderr) goes to `state_dir/logs/<id>.log` with markers stripped, capped at `max_log_mb` (see Config).
- **Daemon restarts**: a job doesn't depend on the daemon or its ssh session once it runs. The worker runs the command with its output going through a `tee` that the worker starts outside the job's process group (and that ignores SIGINT, SIGHUP and a closed stdout), which copies it to the host. The copy keeps the newest output and never takes more than `max_log_mb` of the host's disk: a small writer (a bash function and one `head` per part) puts it in parts of a quarter of that (`~/.loadbearer/run/<id>.out.0`, `.1`, ...), and once a part gets its first byte the part four before it is deleted, so the host has the last three quarters of `max_log_mb` or more (all of it, for smaller output); the command's exit code goes to `run/<id>.rc`, written by the job's shell on exit (a command that mentions `exec`, `trap`, `source`, `eval` or `. ` runs in a subshell of its own, so that it can't skip that). A job's files there stay until a daemon has seen it end (then the worker deletes them with its other finished jobs), or a day after it ended. On a restart (`lb restart`, `systemctl --user restart`, so every deploy and `lb init`) the daemon stops dispatching, closes the running jobs' sessions and leaves the jobs running, saves how many bytes of each one's output it has (counted between the worker's `RUN` and `RAN` markers; `attempts.json` in `state_dir`) and exits, usually within a second. A job still in setup (waiting for a lock, cloning, receiving or checking out its snapshot) gets up to 20 s to finish it: the daemon keeps its session, sends the snapshot if it asks, and leaves the job like the others once its command starts (the log says so). One whose setup takes longer is left where it is and runs again from the start under the next daemon, without using a retry; its worker finishes the step it is in (a clone lands in the host's cache, so the rerun only fetches), frees the cache or snapshot lock it holds and exits before the command starts, because its output has nowhere to go. The unit's `KillMode=process` sends SIGTERM to the daemon alone and leaves the jobs on the daemon's own machine running. On startup the daemon reads the jobs that were running and, for each, starts a worker on its host that picks it up: it follows the job's output from where the last daemon's log ended, waits for the job to end, kills what it left in the background, collects its `--out` files and reports its exit code, as if nothing had happened. If the job printed more than the host keeps while no daemon followed it (between daemons, or while a dropped connection was down), the part that is gone is marked in the log with one `[lb] … N bytes of output dropped here …` line and counted as received, so the next pick-up asks for what follows; the log's own cap counts those bytes as cut. The attempt doesn't count again, `--timeout` still runs from when the attempt began, and the log gets one `[lb]` line saying the daemon restarted. After a crash or `kill -9` the pick-up is exact too: `attempts.json` (saved every 2 s) can be behind, but while a command runs it also holds how many bytes of the job's log aren't that command's output (saved when the command starts and around each `[lb]` line, not per line of output), and the log's length minus those is what the daemon had. A log that already reached `max_log_mb`, or that marks dropped output, is the exception: there the saved offset is used, so its kept tail can repeat up to 2 s of output. If the host can't be reached, the job stays `running` (shown as `reconnecting`) and the daemon tries again with the same backoff as after a lost connection (see above), for up to `unreachable_grace_secs` (30 min, counted from the first failed try and across restarts: `unreachable_since` in `attempts.json`). `lb status` says how long it has left, and `lb hosts` notes it on the host (JSON: the job's `reconnecting_until`, the host's `waiting_jobs`). If the host is still unreachable then, the job is queued again; unlike a job with nothing left to pick up, this uses a retry, as a lost connection does, since the attempt may still be running, and with none left the job ends as `error` (`error_kind` `host_unreachable`). `lb cancel` (or its `--timeout`) gives up on it sooner. Either way what is left there is killed once the host is back (the cleanup below). If nothing of the job is left to pick up (the host rebooted, the job was killed, or its setup outlasted the restart), the daemon runs the cancel kill below (from the job's pidfile) and queues it again from the start. The job didn't fail (the daemon just wasn't there to see what happened to it), so this rerun doesn't use one of its `--retries`/`max_retries`: the job's `attempts` still counts it, and its `restart_reruns` (shown by `lb status ID` and in its JSON, left out while 0) goes up by one, with a `[lb] requeued after the daemon restart; this rerun doesn't use one of the job's retries (1 of 3)` line in its log. That holds for a job's first 3 such reruns; after that each one uses a retry like a lost connection, so a job whose host keeps going down with the daemon can't loop forever, and one with no retries left ends as `error` (`error_kind` `daemon_restart`, exit 255). A job whose setup a planned stop caught never ran its command, so it runs again without either counting. A job that ended while the daemon was down and left its exit code in `run/<id>.rc` (non-zero included) is not run again: that exit code is its result. A job with `--secret` values runs again with them when the unit's file descriptor store kept them (see Security), and otherwise fails (`secrets_lost`, with an `error` saying why they weren't kept); it is picked up like any other. **Stop or restart?** systemd sends the same SIGTERM for both, so on SIGTERM the daemon asks it for the unit's pending job (`systemctl --user list-jobs <unit>`). A `restart` job, a SIGTERM with no job (`kill`, `systemctl kill`), a SIGTERM outside systemd, and a stop while the user manager itself is stopping (reboot, logout without linger: the daemon comes back with the machine) all count as a restart. A real stop (`systemctl --user stop` or `disable --now`, and Ctrl-C of `lb serve` in a terminal) stops the running jobs instead: the daemon leaves them as above, then runs the cancel kill below on each one's host and queues it again. That attempt doesn't count against its retries and the next daemon runs the job from the start; a job with `--secret` values ends as `error` (`secrets_lost`), since its values don't outlive a stop. A job whose host doesn't confirm the kill within about 15 s stays `running` and is picked up as after a restart. Clients following a job (`lb run`, `lb logs -f`, `batch`, `shard`, `each`) retry for 60 s while the daemon is unreachable and then carry on; after that they exit 69 and the job is still there. Drained hosts stay drained (see below).
- **Drain and enable**: `lb drain HOST` stops new jobs going to the host (running ones finish) and `lb enable HOST` lets them go there again. The daemon saves the drained hosts in `drained.json` in the state dir (written as a temp file, then renamed) on every drain and enable, and reads it at startup before it dispatches anything, so a drain lasts across restarts and deploys until `lb enable`. A host is drained at startup if the config says `enabled = false` or `drained.json` names it. `lb enable` enables the host either way and forgets its saved drain, but a host with `enabled = false` starts drained again after the next restart: change the config to enable it for good. A missing or unreadable `drained.json` counts as no drains, and names that are no longer in the config are ignored. `lb hosts` and `lb doctor` show a drained host as `drained`.
- **Cancel and timeout**: Linux sends `kill -TERM -- -<pgid>`, then `KILL`; Windows runs `taskkill //F //T //PID <winpid>`, which also kills native child processes. A cancel flag stops jobs that haven't started their command yet; a job that ends while its flag is set reports exit code 143 on every OS.
- **CPU priority** (separate from `--priority`, which only orders the queue): with `low_cpu_priority` (the default) the job's subshell lowers its own priority before running the command, and every child inherits it. Linux: `renice -n 10` and `ionice -c 2 -n 7` on itself, so its pid and process group don't change. Windows: Git Bash has no `renice`, so the subshell `exec`s `nice -n 10 bash -c <command>`; Cygwin keeps the pid (and `/proc/<pid>/winpid` follows the exec, so cancel still finds the tree) and maps nice 10 to the below-normal priority class, which native Windows children inherit too. The probe still counts niced CPU time as busy.
- **SSH**: the system `ssh` binary, so `~/.ssh/config`, keys and `known_hosts` apply. `BatchMode=yes`, host key checking stays on, and `ControlMaster`/`ControlPersist` sockets are reused: one pool per 8 workers (under sshd's `MaxSessions=10`), each brought up one at a time so a burst of jobs doesn't trip `MaxStartups`.
- **Daemon log** (`journalctl --user -u loadbearer`; `RUST_LOG` sets the level, `info` by default): hosts going online and offline, starts and stops, and one line per unusual job event, so that what happened stays after the job's log is pruned. A lost connection, a requeue, a timeout, a failed cancel or cleanup, a host that can't be reached to pick a job up (once per wait) or that the daemon gives up on, a rerun that uses a retry, and a failed setup are `WARN` lines with `job`, `host`, `attempt` and `reason` fields, where `reason` is the `[lb]` line the job's log gets: `WARN loadbearer::daemon: job event job=3f2a1b4c host=pc-wsl attempt=1 reason="lost connection to pc-wsl (exit 255)"`. A job that ends as `error` gets a `job ended in error` line with its `kind` too. Picking a job up after a restart, a free rerun and each retry's start (`attempt 2 on host laptop`) are `INFO`. Jobs that start and succeed or fail on their own are not logged: `journalctl --user -u loadbearer | grep job=ID` finds one job's lines, and `| grep 'WARN.*host=pc'` what went wrong on a host (the lines have no colour codes unless the daemon runs in a terminal).

## Requirements

`lb` is one binary with three roles: the **daemon** (`lb serve`, on one always-on machine), **workers** (the machines that run jobs; nothing is installed on them) and the **client** (every other `lb` command, which talks to the daemon over HTTP).

| | Linux | macOS | Windows | WSL2 |
|---|---|---|---|---|
| Daemon (`lb serve`) | supported | untested | no | untested |
| Worker host | supported | no | supported | supported |
| Client (`lb run`, `lb hosts`, ...) | supported | supported | supported | supported |

- **Daemon**: Linux with the system `ssh` client, `git` (for `--here` snapshots), GNU `df`, and systemd user units for the service (`lb init` sets it up, or copy `deploy/loadbearer.service`; without systemd, run `lb serve` under any supervisor that sends SIGTERM to stop it). The daemon can also be one of the worker hosts (a host with no `ssh`, run through `sh`). `lb colab setup` also needs `ssh-keygen`, `ssh-keyscan`, `ss` and an sshd that Colab can reach.
  - macOS: it builds and starts (CI checks this), but has never run real jobs: there is no launchd unit, BSD `df` has no `--output`, so the daemon's own free-disk check is missing, and the Mac can't also be a worker.
  - Windows: `lb serve` refuses to start. Windows OpenSSH has no `ControlMaster`, and the daemon relies on SIGTERM and Unix file modes. Run the daemon on a Linux machine or in WSL.
  - WSL2: it is Linux, so it should work, but the service needs systemd enabled in the distro (`[boot] systemd=true` in `/etc/wsl.conf`), and the distro has to stay running.
- **Every worker**: reachable from the daemon with `ssh -o BatchMode=yes <alias>`, so key login with no password or passphrase prompt (an ssh agent is fine), with the host key already in `known_hosts`. Test it with `ssh -o BatchMode=yes <alias> true`; `lb doctor` prints the same kind of command for a host that is offline.
- **Linux workers**: bash 4 or newer, GNU coreutils (`nproc`, `df --output`, `base64 -w`, `du`), `awk`, `tar` and `/proc` (`/proc/stat`, `/proc/meminfo`, `/proc/loadavg`). `gzip` is optional (`--out` archives are compressed when it is there). `git` for `--repo` and `--here`. `renice` and `ionice` (util-linux) for `low_cpu_priority`; without them jobs run at normal priority.
- **Windows workers**: the OpenSSH server (an optional Windows feature), with cmd or PowerShell as its default shell, and [Git for Windows](https://gitforwindows.org/): jobs run in its Git Bash (`C:\PROGRA~1\Git\bin\bash.exe -s`), which brings bash, coreutils, `tar`, `gzip` and `git`. The probe calls `powershell.exe` for load and memory, and cancel uses `taskkill`, both part of Windows. No WSL needed. Tested on Windows 11 with Git for Windows' bash 5.2.
- **WSL2 (or WSL1) workers**: a distro reached through its Windows machine's ssh alias, with `shell = "wsl.exe -d <distro> -- bash -s"`. The distro needs what a Linux worker needs. See [WSL hosts](#wsl-hosts).
- **macOS workers**: not supported. The probe reads `/proc` and uses GNU `nproc` and `df`, the worker script needs bash 4 or newer (macOS ships 3.2), and `os` in the config can only be `linux` or `windows`.
- **GPU workers**: NVIDIA: the driver's `nvidia-smi` on the job shell's `PATH` (Linux, WSL2 and Windows Git Bash all have it). AMD: ROCm's `rocm-smi` or `amd-smi` on the `PATH`, which means a Linux host: neither exists on Windows, and AMD doesn't support them inside WSL. AMD support is tested against the JSON these tools print as documented, not on AMD hardware. Intel GPUs aren't scheduled.
- **Client**: any machine that can reach the daemon's HTTP port. It needs `git` for `--here`, and nothing else. The daemon listens on `127.0.0.1`, so from another machine use an ssh tunnel (`ssh -L 7878:127.0.0.1:7878 <daemon machine>`) or bind it to a private address with a `token` (see [Security](#security)), then point the client at it with `--url`/`LB_URL` and `--token`/`LB_TOKEN`. On Windows the client works from cmd, PowerShell or Git Bash, and finds its config under `%USERPROFILE%\.config\loadbearer\` when `HOME` isn't set. CI builds the client on macOS and Windows and runs basic commands; day-to-day use has been on Linux.
- **Colab**: a runtime paid for with compute units, and an sshd on the daemon's machine that Colab can reach. See [COLAB.md](COLAB.md).
- **Building**: Rust 1.88 or newer (`rust-version` in `Cargo.toml`; CI checks it). No C toolchain beyond what `cargo` needs for `aws-lc-rs` (a C compiler; on Windows, the MSVC build tools).

## WSL hosts

A Windows machine can also lend its cores as a Linux host, through a WSL2 (or WSL1) distro. Nothing listens inside the distro: lb reaches it over the Windows machine's ssh alias and starts the job shell with `wsl.exe`.

```toml
[[host]]
name = "laptop-wsl"
ssh = "my-laptop"                             # the same alias as the Windows host
os = "linux"
shell = "wsl.exe -d Ubuntu-24.04 -- bash -s"  # jobs run inside the distro
dedicated = true                              # same machine as "laptop": only take jobs that ask
gpus = 0                                      # leave the GPU to the Windows host
tags = ["cargo", "wsl"]                       # what a job may ask for to land here
```

Set the distro up once. On the Windows machine:

```sh
wsl.exe --install -d Ubuntu-24.04 --no-launch
wsl.exe -d Ubuntu-24.04 -u root            # a root shell in the distro, for the next block
```

In that root shell (this example installs Rust):

```sh
useradd -m -s /bin/bash lb
printf '[user]\ndefault=lb\n\n[interop]\nappendWindowsPath=false\n' > /etc/wsl.conf
apt-get update && apt-get install -y build-essential git curl ca-certificates pkg-config libssl-dev
su - lb -c 'curl -sSf https://sh.rustup.rs | sh -s -- -y'
for b in cargo rustc rustup rustfmt rustdoc cargo-fmt cargo-clippy clippy-driver; do ln -sf /home/lb/.cargo/bin/$b /usr/local/bin/$b; done
```

Then `wsl.exe --terminate Ubuntu-24.04` on the Windows machine, so `/etc/wsl.conf` takes effect, and restart the daemon.

- Jobs run in `bash -s`, which reads neither `~/.profile` nor `~/.bashrc`, so tools must be on the default `PATH`. That is why the cargo commands are linked into `/usr/local/bin`.
- A dedicated host matches only its name and the tags in its config, not the tools the probe finds. List the tools jobs will ask for in `tags`.
- The two entries are one machine. The Windows host sees the distro's work as outside load and takes fewer jobs; the WSL host can't see Windows work. `dedicated = true` keeps plain jobs from filling both at once, but tool jobs and plain jobs running together can still overbook the machine for a while.
- The probe and the warm sessions keep the distro, and so the WSL2 virtual machine, running while the Windows machine is on. It holds memory (up to half the machine's RAM by default; cap it in `%UserProfile%\.wslconfig`). Leave machines that are short of RAM as plain Windows hosts.
- `nvidia-smi` works inside WSL, so without `gpus = 0` the same card would be offered twice.
- **WSL1** works too, for a machine with virtualization turned off in its firmware (WSL2 then fails with `HCS_E_HYPERV_NOT_INSTALLED`): run `wsl.exe --set-default-version 1` before `--install` (and set it back to 2 after, if you like). There is no virtual machine, so it holds no memory of its own, and lb reads free memory from `MemFree + Buffers + Cached` since WSL1 has no `MemAvailable`. Two things to check inside the distro: WSL1 copies Windows' DNS servers, which can be unusable placeholders (`fec0:0:0:ffff::1`), so add `[network]` `generateResolvConf=false` to `/etc/wsl.conf` and write your own `/etc/resolv.conf`; and if `apt-get update` hangs, point `/etc/apt/sources.list.d/ubuntu.sources` at another mirror.

## Config

Default path `~/.config/loadbearer/config.toml` (override with `--config` or `LB_CONFIG`). See [`examples/config.toml`](../examples/config.toml).

| Key | Default | Meaning |
|---|---|---|
| `listen` | `127.0.0.1:7878` | API address. Keep it on loopback. |
| `token` | none | Bearer token; required if `listen` isn't loopback. |
| `probe_interval_secs` | 10 | Seconds between probes. |
| `probe_timeout_secs` | 20 | Probe timeout. |
| `offline_after` | 3 | Failed probes before an online host goes offline. |
| `max_retries` | 2 | Reruns after a lost connection, or after a daemon restart found nothing of the job left to pick up once its 3 free reruns are used (see Daemon restarts). |
| `reconnect_secs` | 600 | After a running job's connection drops, how long the daemon keeps reconnecting to its host to pick it up there before running it again elsewhere. 0: run it again right away. |
| `unreachable_grace_secs` | 1800 | The same after a daemon restart: how long a running job waits for its unreachable host before it runs again elsewhere, using a retry (see **Daemon restarts**). 0: run it again at the first failed try. |
| `state_dir` | `~/.local/state/loadbearer` | Logs, `jobs.json`, ssh sockets. |
| `history_hours` | 24 | How long finished jobs are kept, with their logs and unfetched `--out` files, for `lb status`, `lb logs` and `lb fetch` (see **Job history**). At least 1. |
| `max_log_mb` | 100 | Largest log one job may write on the daemon (0: no cap). Past half of it, output goes to a ring file that keeps the newest bytes, and when the job ends the log gets a line saying how much was cut, then that tail. The job keeps running and keeps its exit code. |
| `min_free_disk_mb` | 1024 | A host with less free disk than this (on its `base_dir` filesystem) gets no new jobs. Running jobs carry on. |
| `prune_mirrors_days` | 14 | Delete a host's `--repo` mirrors (in `base_dir/cache`) that no job has used for this many days. 0 keeps them all. |
| `snapshot_max_gb` | 5 | Size cap for the `--here` snapshots kept on the daemon (`state_dir/snapshots`) and for those cached on each host; least recently used ones go first (see **Snapshots**). Snapshots in use stay, so it can be exceeded for a while. 0 keeps only those in use or just used. |
| `colab_dir` | `colab/` next to the config | Keys and files for Colab hosts. |
| `tools` | `["cargo", "go", "python3", "node", "docker", "blender"]` | Commands the probe looks for on each host's job `PATH`; each one found becomes a tag. Can't be an OS, `gpu`, `nvidia`, `amd`, `colab` or a host name (a default tool named like a host is left out). `[]` turns it off. |

Each `[[host]]`:

| Key | Default | Meaning |
|---|---|---|
| `name` | required | Also a tag. |
| `ssh` | none (local) | ssh alias from `~/.ssh/config`. |
| `os` | `linux` | `linux` or `windows` (also a tag). |
| `shell` | `bash -s` / Git Bash | Command that reads a bash script on stdin. |
| `slots` | probed cores | Job slots. |
| `gpus` | GPUs found | GPUs jobs may use: N keeps the first N found (NVIDIA first, then AMD), 0 keeps jobs off them. Without a probe that finds any, N GPUs of unknown vendor, handed out through `CUDA_VISIBLE_DEVICES`. |
| `reserve_cores` | 0 | Slots kept free (e.g. for other services). |
| `tags` | `[]` | Extra tags for `--requires` (on top of the OS, the name and the tools found). |
| `enabled` | true | Start drained when false (see **Drain and enable**). |
| `dedicated` | false (true for Colab) | Only take jobs that require this host's name or one of its own tags. |
| `fallback` | true for the host without `ssh` (the daemon's own machine), else false | Only take a job when no other eligible host has room for it. |
| `colab` | none | `{ port = 22001 }`: a Colab runtime whose tunnel lands on that loopback port. Leave `ssh` out. `lb colab setup` adds it. |
| `respect_external_load` | true | Subtract CPU use that isn't ours, and skip the host while it is overloaded (Linux: load above the core count). |
| `low_cpu_priority` | true | Run jobs at low priority so the machine stays responsive: `nice` 10 and best-effort I/O 7 on Linux, below-normal priority class on Windows. false runs them at normal priority. |
| `base_dir` | `~/.loadbearer` | Work, run and cache dirs on the host (kept at mode 700 unless it is the home dir). |
| `cache_max_gb` | 20 | Size cap for the job caches (`LB_CACHE`) on the host; least recently used ones go first. 0 keeps none for long. |
| `warm_sessions` | 2 | Idle worker shells kept open so a job starts without a new ssh session. 0 opens one only when a job needs it. |

## CLI

`lb --help` and every `lb <command> --help` include examples; `lb guide` is the short version. Every command takes `--json`.

```sh
# Test uncommitted work: send this git working tree (untracked files too, ignored ones not)
lb run --here --requires cargo -- 'cargo test'

# CI step: check out a revision, run tests on a host with cargo, fail the step if they fail
lb run --repo https://github.com/me/app.git --rev "$GITHUB_SHA" --requires cargo --timeout 30m -- 'cargo test --locked'

# Batch: one command per line; prints a per-job summary (host, exit code, time)
printf 'make lint\nmake test\nmake docs\n' | lb batch -

# Simulation sharding: N copies with LB_SHARD=0..N-1 and LB_SHARDS=N
lb shard -n 64 --timeout 2h -- './sim --part $LB_SHARD --of $LB_SHARDS --out /shared/run1'
lb shard --auto -- 'python sweep.py --seed $LB_SHARD'     # N = free slots right now

# Priorities: big sweeps yield, a quick check someone waits on goes first
lb shard -n 400 --priority low -- './sim --part $LB_SHARD'
lb run --priority high -- 'cargo check'

# Incremental builds: LB_CACHE is kept between jobs (one per repo per host)
lb run --repo https://github.com/me/app.git --requires cargo -- 'CARGO_TARGET_DIR=$LB_CACHE/target cargo test'

# Every machine once; pin to one machine with --requires <host>
lb each -- 'uname -a'
lb run --requires desktop -- 'uname -a'

# GPU work: each job gets a whole GPU to itself. --here sends the scene, --out brings the frame back
lb run --here --requires blender --gpus 1 --out 'frames/*' -- 'blender -b scene.blend -o //frames/f_#### -f 1'
lb shard -n 4 --here --gpus 1 --out 'frames/*' -- 'blender -b scene.blend -o //frames/f_#### -f $((LB_SHARD+1))'  # into shard-0/ .. shard-3/
lb shard --auto --gpus 1 -- './render --part $LB_SHARD'   # one shard per free GPU

# A Google Colab runtime (only while its notebook runs; costs compute units)
lb colab setup; lb colab secret
lb run --requires colab --gpus 1 -- 'nvidia-smi'

# Inspect
lb hosts; lb status; lb logs <id> -f; lb cancel <id>; lb drain laptop; lb enable laptop
```

Exit codes are stable: `lb run` exits with the job's own code; otherwise 69 daemon unreachable, 76 no eligible host, 78 config error, 124 timed out, 125 job setup failed, 130 cancelled, 255 connection lost on every retry. `batch`/`shard`/`each` exit 0 only if every job succeeded.

API (JSON): `PUT /snapshots/{commit}` (a git pack, raw body; `GET` answers 200 if the daemon has it), `POST /jobs`, `POST /jobs/batch` (a list of jobs: all are queued or none), `GET /jobs` (`?last=N`: only the newest N), `GET /jobs/{id}`, `GET /jobs/{id}/log?offset=N` (raw bytes; `x-lb-next-offset`, `x-lb-done`, `x-lb-state` and `x-lb-host` headers), `POST /watch` (`{"jobs":[{"id","offset"}],"wait_ms"}`: new output, base64, for whichever of the jobs has any), `POST /jobs/{id}/cancel`, `GET /jobs/{id}/out` (the job's `--out` files as a tar; `DELETE` drops them), `GET /hosts`, `POST /hosts/{name}/drain`, `POST /hosts/{name}/enable`, `GET /recovery` (what the daemon did with the jobs the one before it left running, see `lb restart`), `GET /health` (`version`, `build`: the git commit it was built from, such as `aa957c7` or `aa957c7-dirty`, or `null` when the build didn't know it; `pid`, `started_ms`, plus `state_dir` and its `state_dir_free_mb`/`state_dir_total_mb`, and `secret_store`: `systemd`, `none` or `unavailable`, with `secret_store_detail` saying what that means for `--secret` jobs). Every answer carries the daemon's version in an `x-lb-version` header and its build in `x-lb-build` (`unknown` when it has none). Nothing polls on a timer: `wait_ms` (up to 25 s) on `GET /jobs/{id}`, on the log and on `/watch` makes the daemon hold the request until the job finishes or prints something, which is how the CLI follows jobs.

## Shell completions and man page

`lb completions <shell>` prints a completion script for bash, zsh, fish, powershell or elvish. It covers commands, flags and fixed values (`--priority`, shells), not host names or job ids. Install it once, and again after upgrading `lb`:

```sh
# bash (also Git Bash)
mkdir -p ~/.local/share/bash-completion/completions && lb completions bash > ~/.local/share/bash-completion/completions/lb
# zsh: put `fpath=(~/.zfunc $fpath)` in ~/.zshrc before `compinit`
mkdir -p ~/.zfunc && lb completions zsh > ~/.zfunc/_lb
# fish
lb completions fish > ~/.config/fish/completions/lb.fish
# PowerShell: add this line to $PROFILE
lb completions powershell | Out-String | Invoke-Expression
# elvish: add this line to ~/.config/elvish/rc.elv
eval (lb completions elvish | slurp)
```

The man page comes from the binary too, so it always matches `lb --help`. `lb man` prints `lb(1)` (`lb man | man -l -` to read it); `lb man --dir ~/.local/share/man/man1` writes it and a page per command (`man lb-run`).

## Agents

- `lb guide` (alias `lb agent-help`) prints [`docs/AGENT_GUIDE.md`](AGENT_GUIDE.md), compiled into the binary.
- `lb setup-agents` installs [`agent/skills/loadbearer/SKILL.md`](../agent/skills/loadbearer/SKILL.md) and a short instructions block between `<!-- loadbearer:start -->`/`<!-- loadbearer:end -->` markers. Re-running it updates the block in place. Run `lb setup-agents --list` to see the targets. Today they are Claude Code (`~/.claude`), Codex (`~/.codex`) and Antigravity under T3 (`~/.t3/userdata/providers/antigravity/*/config`, the only place it was found to read skills and rules; rerun after T3 recreates that dir). Adding an agent is one entry in `TARGETS` in `src/agents.rs`.
- Agents working inside this repo find the same skill at `.agents/skills/loadbearer/SKILL.md`.

## Security

The full model is in [SECURITY.md](SECURITY.md). In short:

- Anyone who can reach the API can run any command, as you, on every configured machine. Treat the token like an SSH key and keep the config `chmod 600`.
- The API listens on `127.0.0.1` by default. Without a token, every local user on the daemon's machine can reach it, so set one on a shared machine. A non-loopback `listen` without `token` is refused at startup; with a token every request but `/health` needs `Authorization: Bearer <token>`. Without a token, requests whose `Host` isn't an IP address or `localhost` get 403 `bad_host` (this stops DNS rebinding from a web page). Prefer an SSH tunnel or Tailscale over opening the port.
- Jobs run as each host's ssh user; nothing listens on the hosts. Workers keep `base_dir` at mode 700. SSH runs with `BatchMode=yes` and normal host key checking.
- `state_dir` is private to your user (700 dirs, 600 `jobs.json` and logs); `lb doctor` fails if anything there is open to others.
- `--here` sends what `git add -A` sees: an untracked `.env` that isn't gitignored is sent.
- `--secret` values stay in the daemon's memory only: never in `jobs.json`, the daemon's log or the API (`NAME: "***"`). Under the systemd unit, the values of unfinished jobs also live in a memfd held in systemd's file descriptor store, so queued jobs, and jobs that must run again, keep them across a `systemctl restart` or a crash (see [SECURITY.md](SECURITY.md#--secret)); without it they fail after a restart (`secrets_lost`). `lb doctor`'s `secrets` check says whether the running daemon keeps them, and why not.

## Limitations

- A tool tag only means the command is on the job's `PATH`: not its version, and not that it works (`docker` with Docker Desktop stopped still counts). Tools are found when their name is the command (`python3`, not `python`), and only those in `tools`; add others there or tag hosts by hand.
- Private repos need git credentials (credential helper or deploy key) on each host.
- A mirror is pruned by time since a job last used it, not by size, and only on hosts that run jobs. A job that runs longer than `prune_mirrors_days` could lose the mirror its shared clone reads objects from.
- `--out` sends at most 256 MB per job, base64 over the job's ssh session, so it moves at about 3/4 of the network speed from the host to the daemon (a home upload link can be the limit). Files come back once: after `lb run`/`batch`/`shard`/`each` or `lb fetch` copies them, the daemon deletes them, and unfetched ones are deleted after a day. Nothing comes back from a cancelled or timed-out job.
- Jobs get no stdin. Local files reach a job only through `--here`, which needs a git repository: ignored files are left out, submodules are not included (their directories are empty), and the job sees a one-commit history (`git log` shows the snapshot, not your commits). The snapshot must be at most 256 MB compressed. Each new snapshot is sent whole to each host once (no deltas against earlier ones).
- Load and free disk come from probes up to `probe_interval_secs` old, so a burst of jobs can still fill a disk between probes.
- `--mem` trusts jobs to allocate what they asked for within about 10 s; a job that keeps growing after that, or uses more than its `--mem`, can still push a host into swap. A big `--mem` job can wait a long time while smaller jobs keep taking memory.
- GPU scheduling covers NVIDIA (`nvidia-smi`) and AMD on Linux (`rocm-smi` or `amd-smi`); AMD support hasn't been tried on real AMD hardware. No Intel GPUs, and no AMD GPUs on Windows hosts. rocm-smi's GPU numbering usually matches ROCm's, but AMD doesn't promise it on every system. A job's GPUs are all one vendor.
- GPU sharing is bookkeeping, not isolation: nothing stops a shared job from using more memory or compute than it asked for, and an out-of-memory error in one can come from its neighbour. GPU memory comes from probes up to `probe_interval_secs` old, so memory something else grabs between probes isn't seen until the next one. A share is a whole-GPU fraction of time, not a slice of the hardware (no MIG or MPS). A share can't span GPUs: `--gpus 1.5` is refused. A whole-GPU job waiting behind shared jobs holds back one GPU on every host it could use, which can leave shared work queued there until it starts.
- Colab hosts are online only while their notebook runs, and Colab stops an idle or closed-tab runtime.
- A daemon restart picks running jobs up where they are, and a stop (`systemctl --user stop`, Ctrl-C) stops them, but: a job whose setup (clone, snapshot upload) needs more than the 20 s a restart gives it runs again from the start (without using a retry; a finished clone or snapshot on the host is reused, a half-sent snapshot is sent again); one whose host rebooted or that died meanwhile runs again and uses a retry; a host keeps only the newest `max_log_mb` (at least three quarters of it) of a job's output, so older output that no daemon followed is lost, and the log says how many bytes; after a crash, a log already cut at `max_log_mb` can repeat up to 2 s of output in its kept tail; a job whose host is unreachable stays `running`, even through a stop, for up to `unreachable_grace_secs` (30 min), and then runs again elsewhere from the start, using a retry. Telling a stop from a restart relies on systemd: under another supervisor, or with `lb serve` sent SIGTERM by hand, every shutdown is a restart (Ctrl-C is a stop), and `systemctl kill` signals the jobs on the daemon's machine too. Treating a reboot or logout as a restart is untested. Jobs with `--secret` values that are queued, or must run again, keep them only under the systemd unit (systemd 227 or newer) and lose them on `systemctl stop`, or when the daemon runs by hand (`lb serve` in a terminal, WSL1): they fail with `secrets_lost`, whose `error` says which; submit them again. A unit installed by an older `lb` still kills the jobs on the daemon's own machine at every restart and keeps no secrets; `lb init --keep-config` installs the current one (`lb doctor` checks).
- A dropped connection is only noticed when ssh gives up on it (`ServerAliveInterval=15`, `ServerAliveCountMax=4`: about a minute). A job whose host stays unreachable past `reconnect_secs` runs again elsewhere while its first copy may still run on that host (a network split rather than a sleep or a crash); that copy is killed once the host answers, and if it ends meanwhile its result is ignored. The same goes for a job whose host stays unreachable for `unreachable_grace_secs` after a daemon restart.
- Clients following a job give up after the daemon has been unreachable for 60 s (exit 69); the job itself is not lost.
- Priorities are strict and nothing is preempted: while a high-priority job waits for room (even room taken by work that isn't ours), lower-priority jobs stay off the cpus and GPUs it claims. Give such jobs a `--queue-timeout`.
- A log over `max_log_mb` keeps only its first and last output; the middle is gone. While the job runs, followers see the start and the cut notice; the end arrives when it finishes.
- Hosts are Linux or Windows (Git Bash); `os` has no macOS value. The daemon runs on Linux, as a systemd user unit.
- One daemon on one machine holds the queue. While it is down, nothing new is dispatched; running jobs keep running and are picked up when it comes back (see **Daemon restarts**).

## Compared with other tools

What each one is for, and where lb differs. Facts about the other tools are from their own docs.

- **GNU parallel** (`--sshlogin`) runs a list of commands over ssh with nothing installed on the remote machines. It can also wait for load (`--load`) and free memory (`--memfree`), copy files there and back (`--transferfile`, `--return`) and retry a failed job on another machine. Each invocation schedules only its own jobs, so two runs at once each fill every job slot they were given (unless `--load` holds them back). lb is a daemon with one queue: every terminal, script and agent shares the machines through it. On top it has GPU allocation, priorities, tool tags, a job history with logs (`lb status`, `lb logs`), and jobs that are picked up again after a dropped connection or a daemon restart, or move to another machine when a laptop stays away.
- **distcc** spreads C and C++ compiles over machines that run `distccd`. **sccache** caches compiler output (Rust, C/C++ and others), and `sccache-dist` spreads compiles over build servers that must run Linux (or FreeBSD). Both work inside one build, compile step by compile step; lb sends a whole command. They combine: a cargo job on lb can use sccache, and `LB_CACHE` keeps an incremental build dir per machine.
- **Slurm, HTCondor and Nomad** are cluster schedulers, built for many users and many machines, with a service on every node and accounts, quotas or priorities between people. Slurm doesn't run on Windows. HTCondor does, and it started out borrowing idle desktops, which is close to what lb does. Nomad also runs long-lived services. For a lab or a team, use one of them. lb is for one person who doesn't want to run a cluster: hosts need only sshd and bash (Git Bash on Windows), and the setup is one config file and one systemd unit.
- **Ray** is a Python framework: you write tasks and actors with its API and it places them across a cluster. Its docs support multi-machine clusters on Linux only. lb needs no changes to your program and runs any shell command, on Windows hosts too.
- **GitHub Actions self-hosted runners** run workflow jobs that GitHub sends them, on machines that run the runner application, matched by labels. lb runs a command when you type it, on your uncommitted tree with `--here`, and streams the output back. It can also serve as a step inside a workflow: `lb run --repo <url> --rev "$GITHUB_SHA" -- 'make test'`.

## Uninstall

Go in this order: the hosts are cleaned through the daemon, and the agent step uses the `lb` binary.

**1. The hosts.** Everything lb leaves on a host is in its `base_dir` (default `~/.loadbearer`, on Windows `%USERPROFILE%\.loadbearer`): job dirs (`work/`), pidfiles (`run/`), job caches (`jobcache/`, the `LB_CACHE` dirs), `--repo` mirrors (`cache/`) and `--here` snapshots (`cache/here/`). With no jobs running (`lb status`), delete it on every host while the daemon is still up:

```sh
lb each -- 'cd / && rm -rf "${LB_CACHE%/jobcache/*}" && echo "removed ${LB_CACHE%/jobcache/*}"'
```

`${LB_CACHE%/jobcache/*}` is the host's `base_dir`, so this also works for a custom one, on Linux and Windows hosts alike. Each host also prints a harmless `run/<id>.pid: No such file or directory`: the worker writes to the job's pidfile after the command has deleted it. `lb each` skips some hosts:

- Drained hosts: `lb enable HOST` first.
- Dedicated hosts, such as a WSL distro: `lb run --requires HOST -- '<the same command>'`.
- Offline hosts: `ssh ALIAS 'rm -rf ~/.loadbearer'` once they are back.
- Colab runtimes: skip them. Colab deletes a runtime when it is released.

Then stop the daemon (step 4) soon. A worker shell that starts in between makes a few empty dirs again; `ssh ALIAS 'rm -rf ~/.loadbearer'` removes them.

**2. Agent skills and instructions** (only if you ran `lb setup-agents`, on each machine where you ran it). `lb setup-agents --dry-run` lists the files it manages here; the ones marked `unchanged` or `would update` exist. For each agent root, delete the skill folder and the block between the `<!-- loadbearer:start -->` and `<!-- loadbearer:end -->` markers, which leaves the rest of the file alone:

```sh
for root in ~/.claude ~/.codex ~/.t3/userdata/providers/antigravity/*/config; do
  [ -d "$root" ] || continue
  rm -rf "$root/skills/loadbearer"
  for f in "$root/CLAUDE.md" "$root/AGENTS.md"; do
    [ -f "$f" ] && sed -i '/<!-- loadbearer:start -->/,/<!-- loadbearer:end -->/d' "$f"
  done
done
```

If lb created one of those instruction files, it is empty now and you can delete it.

**3. Colab** (only if you ran `lb colab setup`). Remove the tunnel key's line from `authorized_keys` (or from the file you gave `--authorized-keys`):

```sh
sed -i '/loadbearer-colab-tunnel$/d' ~/.ssh/authorized_keys
```

The keys, `known_hosts`, `tunnel-guard`, `setup.json` and the notebook are in the colab dir, `~/.config/loadbearer/colab/`, which step 4 deletes along with the config. If `colab_dir` points elsewhere, delete that dir. In Colab, delete the `LB_COLAB` secret (key icon) and the uploaded `loadbearer-colab.ipynb` (in Google Drive under `Colab Notebooks`).

**4. The daemon's machine.** If your config sets `state_dir` or `colab_dir`, note them first (`grep -E '^(state_dir|colab_dir)' ~/.config/loadbearer/config.toml`) and delete those paths instead of the defaults below.

```sh
systemctl --user disable --now loadbearer         # stops the daemon, its running jobs, workers and ssh sessions
rm -f ~/.config/systemd/user/loadbearer.service ~/.config/systemd/user/loadbearer.service.bak
systemctl --user daemon-reload
rm -rf ~/.local/state/loadbearer                  # state_dir: logs, jobs.json, ssh sockets (mux/), snapshots, --out files
rm -rf ~/.config/loadbearer                       # config.toml and colab/
rm -f ~/.local/bin/lb                             # the binary
cargo uninstall loadbearer                        # only if you used cargo install
sudo rm -f /usr/local/bin/lb                      # only if you made that link (see Install)
command -v lb                                     # prints nothing once every copy is gone
```

If you ran `loginctl enable-linger` only for lb, `loginctl disable-linger` turns it off again.

## Versions and upgrading

loadbearer follows [semantic versioning](https://semver.org/). While it is 0.x, a minor release (0.1 to 0.2) may change the config, the HTTP API, the `--json` output or the files in `state_dir`; patch releases (0.1.0 to 0.1.1) don't. Every such change is listed in that version's notes on the [releases page](https://github.com/JustinasLa/loadbearer/releases) with what to do about it. From 1.0, only a major release breaks them.

To upgrade, read the [release notes](https://github.com/JustinasLa/loadbearer/releases) since your version, replace the `lb` binary, then restart the daemon:

```sh
curl -fsSL https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.sh | sh   # the latest release; LB_VERSION=v0.2.0 picks one
lb restart                            # the daemon keeps running the old binary until restarted
lb doctor                             # its version check passes once both match
```

- The `lb` client and the daemon must run the same build. `lb --version` prints the version and the git commit it was built from, such as `lb 0.1.0 (aa957c7)` (`-dirty` when tracked files had changes); the commit comes from `git` at build time, or from `.cargo_vcs_info.json` in a crates.io tarball, or `LB_BUILD=...` in the build's environment, and is left out when none of them has one. `lb` prints a warning on stderr (never on `--json` stdout) when the daemon runs another version, or the same version from another commit, and `lb doctor` fails its `version` check. Builds are compared only when both know their commit; a daemon from before builds were reported counts as another build, and a daemon too old to report its version gets no warning. The check's fix is `lb restart`, or `lb init --keep-config` when the systemd unit starts another `lb` binary than the one you ran.
- `lb doctor` also catches a daemon still running a binary that was replaced after it started (two builds of one dirty tree have the same commit): when the daemon runs on this machine under your user (Linux only), it reads `/proc/<pid>/exe`, and a file marked deleted (replaced by a rename, as installs and `cargo build` do) or newer than the daemon's start fails the `version` check with `the daemon runs an older lb than PATH (installed TIME)`. It says nothing for a remote daemon or on other systems.
- Running jobs keep running through the restart and the new daemon picks them up (see Daemon restarts under [Internals](#internals)). The stop is done by the daemon that is running, so when upgrading from a version without this, that last stop still reruns them from the start. Units installed by those versions kill the jobs on the daemon's machine at every stop and keep no `--secret` values: run `lb init --keep-config` once after upgrading.
- Queued jobs and job history carry over: a new daemon reads the `jobs.json` an older one wrote (and moves its finished jobs to `history.jsonl`, see **Job history**). If it finds a job it can't read (after a downgrade, say), it skips that job, keeps the original file as `jobs.json.unreadable-<ms>` (or `history.jsonl.unreadable-<ms>`) in `state_dir` and starts anyway. A daemon from before `history.jsonl` reads only `jobs.json`, so after going back to one, `lb status` lists no jobs that finished under the newer daemon.
- The config is strict: an unknown key stops the daemon with an error naming it, so a typo doesn't go unnoticed. New keys always have defaults, so an old config works with a new daemon; a key that is renamed or removed is listed in the release notes. Going back to an older version means removing keys it doesn't know.
- Hosts need nothing: the daemon sends them the scripts they run over ssh. Rerun `lb setup-agents` so agents get the new skill and guide, and, if the release notes say so, `lb colab setup` for a new notebook.

## Development

Tests: `cargo test` (unit tests, an in-process daemon with local fake hosts, and doc checks).

**Releases** (`.github/workflows/release.yml`): set `version` in `Cargo.toml`, merge, then tag that commit and push the tag. The GitHub Release is the changelog: its notes are generated from the PRs merged since the last tag, so a PR that changes the config, the HTTP API, `--json` or `state_dir` says what users must do under **Upgrade notes:** in its description, and those lines go at the top of the release notes:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The workflow checks that the tag matches `Cargo.toml`, builds every target (`--locked`), smoke-tests the binaries, installs them through `install.sh` from a local web server (and checks it refuses a bad checksum), then publishes the GitHub Release with the archives, `.sha256` files and `SHA256SUMS`, and notes generated from the merged PRs. A tag with a `-` (`v0.2.0-rc.1`) makes a pre-release, which `latest` skips. Running the workflow by hand (Actions > Release > Run workflow), or a PR that changes it or `install.sh`, does everything except publish.
