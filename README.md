<div align="center">

# loadbearer

**Turn the computers you already own into one big one.**

Type one command. loadbearer runs it on whichever of your machines has the most room,
or splits a big job across all of them, and brings the results back to your screen.

</div>

<p align="center"><img src="docs/img/hero.svg" alt="One command split across a Linux server, a Windows PC and a Windows laptop, in proportion to how much free CPU each has" width="100%"></p>

## Why

Most people have a desktop, a laptop and maybe a server, and most of the time all but one of them sit idle. Meanwhile the one you're on grinds through tests, builds or simulations.

loadbearer puts the idle ones to work. It keeps an eye on how busy each machine is and sends work where there's room, so a pile of work that would queue up on one computer runs on all of them at once.

## How it works

<p align="center"><img src="docs/img/how-it-works.svg" alt="Step 1: you type one command. Step 2: loadbearer picks the machine with the most free CPU. Step 3: the output and exit code come back to you." width="100%"></p>

A small background service runs on one always-on machine. It reaches the others over SSH, the same secure connection you'd use to log in to them yourself. **Nothing gets installed on the other machines.**

## See it

Real output from three real machines: a Linux server, a Windows desktop and a Windows laptop.

<p align="center"><img src="docs/img/terminal.svg" alt="Terminal output of lb hosts, lb shard -n 24 and lb run" width="100%"></p>

The 24 jobs were split 4 / 10 / 10. The server keeps a core free for its other work, and loadbearer noticed 3 of the laptop's cores were busy with something else, so it got fewer jobs than its 22 cores would suggest.

## What you can do with it

| | |
|---|---|
| 🧪 **Run tests and builds** on the least busy machine, from your terminal or from CI. | 🧮 **Split a simulation** into 64 pieces and run them on every core you own. |
| 🖥️ **Run something on every machine** at once, e.g. check updates or disk space. | 🤖 **Let AI coding agents** (Claude Code, Codex, Antigravity) offload heavy work for you. |

## What makes it nice

- **Nothing to install elsewhere.** Linux machines just need bash; Windows machines need Git for Windows. No agents, no containers, no WSL.
- **Fair by default.** Work is split by how much free CPU each machine *actually* has right now, including load from things that aren't loadbearer.
- **Shrugs off flaky machines.** If a laptop goes to sleep mid-job, the job reruns on another machine. When the laptop wakes up, it's used again.
- **Fast.** A job starts in milliseconds: about 7 ms on the local machine and 40-60 ms on the others. 300 small jobs across three machines finish in a quarter of a second.
- **Private.** Everything stays on your own machines. The control service only listens on the local machine unless you deliberately open it up (and then needs a password-like token).
- **Plays well with scripts.** A job's success or failure becomes the command's own, so `lb run -- make test` drops into any script or CI pipeline unchanged.

## Get started

You need: a Linux machine that's always on (it runs the scheduler), SSH access from it to your other machines, and Rust to build.

```sh
cargo build --release && install -m 755 target/release/lb ~/.local/bin/lb
sudo ln -sf ~/.local/bin/lb /usr/local/bin/lb        # so non-login shells (and agents) find it
mkdir -p ~/.config/loadbearer && cp examples/config.toml ~/.config/loadbearer/config.toml   # list your machines
cp deploy/loadbearer.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now loadbearer
lb doctor                                           # checks everything, prints fixes
```

Then try it:

```sh
lb hosts                                            # are all machines online?
lb each -- 'uname -a'                               # once on every machine
lb run -- 'cargo test'                              # one job on the best machine
lb shard -n 64 -- './sim --part $LB_SHARD'          # 64 pieces across everything
```

The config is a short list of your machines. See [`examples/config.toml`](examples/config.toml).

For AI agents: `lb guide` prints a one-page cheat sheet, and `lb setup-agents` teaches Claude Code, Codex and Antigravity how to use it.

## Learn more

- **[Reference](docs/REFERENCE.md)**: how scheduling works, every config option, all commands, the HTTP API, security and limitations.
- **[Agent guide](docs/AGENT_GUIDE.md)**: the cheat sheet `lb guide` prints.
- **[Contributing](AGENTS.md)**: code layout and how to run the tests.
