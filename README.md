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
- **Private.** Jobs run only on machines you add, and the control service stays local.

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

## Get started

```sh
cargo build --release && install -m 755 target/release/lb ~/.local/bin/lb
mkdir -p ~/.config/loadbearer && cp examples/config.toml ~/.config/loadbearer/config.toml   # list your machines
cp deploy/loadbearer.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now loadbearer
lb doctor                       # checks everything, prints fixes
lb run --here -- 'cargo test'   # this folder's tests, on the best machine
```

More: [reference](docs/REFERENCE.md) · [Colab](docs/COLAB.md) · [agent guide](docs/AGENT_GUIDE.md) · [contributing](AGENTS.md)
