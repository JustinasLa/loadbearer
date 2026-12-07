# Colab runtimes as lb hosts

Google Colab compute units (for example from a Google AI Pro plan) buy GPU and high-RAM CPU runtimes. lb can use one as a host while its notebook runs, for renders, training or any job that needs a GPU you don't have.

## Set up (once)

On the machine that runs the daemon:

```sh
lb colab setup                      # keys, tunnel permission, [[host]] colab, notebook
lb restart                          # load the new [[host]]
lb colab secret                     # copy this value (it holds private keys)
```

`setup` prints where it put the notebook (`~/.config/loadbearer/colab/loadbearer-colab.ipynb`). In Colab:

1. **File → Upload notebook** and pick that file.
2. **Secrets** (key icon on the left): add `LB_COLAB` with the value from `lb colab secret`, and switch on notebook access.
3. **Runtime → Change runtime type**: pick a GPU (T4, L4, A100) or a CPU runtime.

## Use it

Run the notebook's one cell and keep the tab open. Within a few seconds `lb hosts` shows `colab` online, with its GPU in the GPU column. Then:

```sh
lb run --requires colab --gpus 1 -- 'nvidia-smi'
lb shard -n 20 --requires colab --gpus 1 -- './render --frame $LB_SHARD'
```

- The Colab host takes **only** jobs that ask for it (`--requires colab`), so ordinary jobs never spend compute units. Jobs that ask for it while no runtime runs wait in the queue.
- The cell releases the runtime after `IDLE_RELEASE_MINUTES` (default 30) without a running lb job. Stop the cell to disconnect earlier. 0 means never.
- Jobs run as root in the notebook's environment (same `PATH`, CUDA libraries and Python packages). As everywhere, the job's working dir is deleted afterwards: bring results back with `--out GLOB` (up to 256 MB per job), print them, or push them somewhere (a git remote, cloud storage).
- More runtimes at once: `lb colab setup --name colab2` (gets port 22002), restart the daemon, run `lb colab secret` again, and set `HOST = "colab2"` in the second notebook.

## How it works

A Colab runtime can't take incoming connections, so it calls in:

1. The cell starts `sshd` on the runtime (loopback only) with a fixed host key from the secret.
2. It opens a reverse ssh tunnel to this machine: `127.0.0.1:22001` here leads to that sshd.
3. The daemon reaches the runtime at `root@127.0.0.1:22001` with its own key and checks the pinned host key (`lb-colab` in `colab/known_hosts`).

The keys live in `~/.config/loadbearer/colab/`. The key Colab logs in here with is limited in `~/.ssh/authorized_keys` (the line ending `loadbearer-colab-tunnel`) to opening the tunnel ports on loopback. It can't open a shell or reach other ports here. Its only command is `tunnel-guard evict PORT`, which closes a tunnel that an earlier runtime left on the same port.

To undo: delete that authorized_keys line, the `[[host]]` with `colab = ...` in the config and the `colab/` folder, then restart the daemon.

## Notes

- Colab only allows ssh and worker processes on runtimes paid for with compute units: keep a positive balance. See the [Colab FAQ](https://research.google.com/colaboratory/faq.html).
- Colab needs to reach this machine's sshd. `setup` uses its public IPv4 and port 22; pass `--connect HOST[:PORT]` for anything else.
- Without background execution (higher plans only), Colab stops the runtime when the tab is closed for a while.
