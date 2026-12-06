<div align="center">

# loadbearer

**Turn the computers you already own into one big one.**

</div>

<p align="center"><img src="docs/img/hero.svg" alt="24 jobs split across three machines while a training job runs on a Colab GPU; pc goes offline and its jobs move to the others" width="100%"></p>

You type one command. loadbearer sends it to whichever machine has the most free CPU or GPU, or splits it across all of them. If a machine drops off, its work moves to the others.

## How it works

<p align="center"><img src="docs/img/how-it-works.svg" alt="Step 1: you type one command. Step 2: loadbearer picks the best machine, here the one whose GPU is free. Step 3: the output and exit code come back to you." width="100%"></p>

One always-on machine runs the scheduler and reaches the others over SSH. Nothing gets installed on them.

## See it

<p align="center"><img src="docs/img/terminal.svg" alt="Real output of lb hosts, lb shard -n 24, a GPU job on each GPU and a PyTorch job on a Colab T4" width="100%"></p>

## Why it's nice

- **Nothing to install** on the other machines. Linux and Windows both work.
- **Runs the code in front of you.** `--here` sends your project folder as it is, uncommitted changes included, and `--out` brings the result files back.
- **Fair.** Work goes where there's free CPU and memory right now.
- **Stays out of your way.** Jobs run at low priority, so a machine you're using stays quick.
- **GPUs too.** A render gets a whole graphics card to itself: `lb run --gpus 1 -- ...`
- **Borrow Google Colab.** A paid Colab runtime can join as an extra GPU machine while its notebook runs. [How](docs/COLAB.md)
- **Survives sleep and restarts.** A laptop shuts its lid, its jobs rerun elsewhere. Restart loadbearer and its jobs start again.
- **Fast.** Jobs start in milliseconds, and a build can keep its cache between runs.
- **Private.** Jobs run only on machines you add, and the control service stays local. Anyone who can reach it can run commands on all of them, so read the [security model](docs/SECURITY.md) before sharing a machine or opening the port.

## Day to day

```sh
lb run --here -- 'cargo test'                  # test this folder on the freest machine
lb run --here --out 'dist/*' -- 'make dist'    # build somewhere else, get the files back
lb shard -n 40 -- './sim --seed $LB_SHARD'     # 40 copies, spread over every machine
lb run --gpus 1 -- 'python train.py'           # a graphics card to itself
lb run --priority high -- 'cargo check'        # a quick check jumps the queue
lb run --mem 8G -- './big-job'                 # only where 8 GB of memory is free
lb hosts                                       # which machines are on, and how busy
```

Each machine also reports which tools it has, so `--requires cargo` (or `python3`, `docker`, `blender`) picks one that can run the job.

## Requirements

- One always-on Linux machine with systemd runs the daemon. It can run jobs too.
- Every other machine needs passwordless ssh key login from that machine, and bash: Linux as it comes, Windows with [Git for Windows](https://gitforwindows.org/) (WSL distros work too). Macs can't run jobs yet.
- The `lb` command itself runs on Linux, macOS and Windows.
- Prebuilt binaries cover Linux, macOS and Windows. Building from source needs Rust 1.88 or newer.

Full detail and the support matrix: [reference](docs/REFERENCE.md#requirements).

## Get started

```sh
curl -fsSL https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.sh | sh   # prebuilt lb, checksum-verified
lb init                         # pick your machines; starts the daemon and checks everything
lb run --here -- 'cargo test'   # this folder's tests, on the best machine
```

Prebuilt `lb` for Linux (x86_64, arm64), macOS and Windows (PowerShell: `irm https://raw.githubusercontent.com/JustinasLa/loadbearer/main/install.ps1 | iex`). Or from source: `cargo install --git https://github.com/JustinasLa/loadbearer`; [install details](docs/REFERENCE.md#install).

## Why not …?

- **GNU parallel `--sshlogin`** is great for one batch from one terminal. But each run plans only its own jobs, so two runs (or two agents) can pile onto the same machine. lb keeps one queue for everyone and hands out GPUs too.
- **distcc and sccache** make compiling faster. lb runs any command: tests, simulations, renders. Use them together: sccache works fine inside an lb job.
- **Slurm, HTCondor and Nomad** run clusters for many people, with their own service on every machine. lb needs only SSH and bash on yours, and one config file.
- **Ray** runs Python code written for Ray, and its multi-machine clusters are officially Linux only. lb runs the commands you already have, on Windows too.
- **GitHub self-hosted runners** run workflows after you push. lb runs a command now, on code you haven't committed, and the output comes straight back.

More detail: [compared with other tools](docs/REFERENCE.md#compared-with-other-tools).

## Status and limits

loadbearer is version 0.1. It was built for one person's few machines: a Linux server that runs the daemon, plus a Windows desktop and a Windows laptop. Other setups have had little testing.

On purpose, it is not:

- **Multi-user.** Anyone who can reach its API can run commands as you on every machine. It listens only on this machine by default. See the [security model](docs/SECURITY.md).
- **A cluster scheduler.** One daemon on one machine, no accounts or quotas, and a running job is never paused for a more important one.
- **For machines you don't trust.** Jobs run as your user with no sandbox. A host can see the job's code, environment and secrets.

Known limits:

- Hosts run Linux or Windows (Git Bash). No macOS yet. The daemon needs Linux with systemd.
- GPUs must be NVIDIA, and a job gets whole GPUs.
- `--here` needs a git repository and sends at most 256 MB. Ignored files and submodules stay behind.
- `--out` brings back at most 256 MB per job.
- `--mem` picks a machine with room. It doesn't stop a job from using more.
- Restarting the daemon reruns running jobs from the start.

The full list is in the [reference](docs/REFERENCE.md#limitations).

More: [reference](docs/REFERENCE.md) · [security](docs/SECURITY.md) · [Colab](docs/COLAB.md) · [agent guide](docs/AGENT_GUIDE.md) · [uninstall](docs/REFERENCE.md#uninstall)
